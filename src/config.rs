use base64::Engine;
use cpui::{Key, KeyCode, Mods, Shortcut};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use crate::crypto::{self, hex_lower};
use crate::dpapi::{dpapi_protect, dpapi_unprotect};

pub const DEFAULT_HOTKEY_SHOW: &str = "Alt+V";
pub const DEFAULT_HOTKEY_TOGGLE_SYNC: &str = "Ctrl+Alt+S";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSnapshot {
    pub device_id: String,
    pub has_pair: bool,
    pub sync_feature_enabled: bool,
    pub clipboard_feature_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub clip_screenshot_to_clipboard: bool,
    pub clip_connect_latest_only: bool,
    pub silent_start: bool,
    pub show_tray_icon: bool,
    pub hotkey_show: String,
    pub hotkey_toggle_sync: String,
}

impl SettingsSnapshot {
    /// C# 三层同步开关 AND 配对状态（不含连接态）
    pub fn clip_sync_active(&self) -> bool {
        self.sync_feature_enabled
            && self.clipboard_feature_enabled
            && self.clipboard_sync_enabled
            && self.has_pair
    }
}

struct Inner {
    map: Map<String, Value>,
    last_pair_raw: Option<String>,
    cached_secret: Option<[u8; 15]>,
}

pub struct SettingsStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

fn default_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Ifboard")
}

pub fn default_settings_path() -> PathBuf {
    default_dir().join("settings.json")
}

fn read_bool(map: &Map<String, Value>, key: &str, default: bool) -> bool {
    map.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn read_string(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn decode_pair(raw: Option<&str>) -> Option<[u8; 15]> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
    let plain = dpapi_unprotect(&bytes).ok()?;
    if plain.len() != crypto::SECRET_LEN {
        return None;
    }
    let mut s = [0u8; 15];
    s.copy_from_slice(&plain);
    Some(s)
}

impl SettingsStore {
    pub fn open_default() -> Self {
        Self::open(default_settings_path()).expect("open settings.json")
    }

    pub fn open(path: PathBuf) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create config dir failed: {e}"))?;
        }
        let mut map = load_map(&path);
        let mut changed = false;
        let device_id = match read_string(&map, "ClipSyncDeviceId") {
            Some(id) => id,
            None => {
                let id = format!("pc{}", hex_lower(&crypto::random_bytes::<5>()));
                map.insert("ClipSyncDeviceId".into(), Value::String(id.clone()));
                changed = true;
                id
            }
        };
        let _ = device_id;
        let pair_raw = map
            .get("ClipPairProtected")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let cached_secret = decode_pair(pair_raw.as_deref());
        if changed || pair_raw.is_some() {
            // 首次运行只确保 deviceId 落盘；不主动改写开关字段
            if changed {
                write_map_atomic(&path, &map)?;
            }
        }
        Ok(Self {
            path,
            inner: Mutex::new(Inner {
                map,
                last_pair_raw: pair_raw,
                cached_secret,
            }),
        })
    }

    fn refresh_cache(inner: &mut Inner) {
        let pair_raw = inner
            .map
            .get("ClipPairProtected")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if pair_raw != inner.last_pair_raw {
            inner.cached_secret = decode_pair(pair_raw.as_deref());
            inner.last_pair_raw = pair_raw;
        }
    }

    fn snapshot_from(map: &Map<String, Value>, inner: &Inner) -> SettingsSnapshot {
        SettingsSnapshot {
            device_id: read_string(map, "ClipSyncDeviceId")
                .unwrap_or_else(|| "pc0000000000".to_string()),
            has_pair: inner.cached_secret.is_some(),
            sync_feature_enabled: read_bool(map, "SyncFeatureEnabled", true),
            clipboard_feature_enabled: read_bool(map, "ClipboardFeatureEnabled", true),
            // 键不存在时默认 true（对齐 C# 启动后有效运行状态），存在则原样尊重
            clipboard_sync_enabled: read_bool(map, "ClipboardSyncEnabled", true),
            clip_screenshot_to_clipboard: read_bool(map, "ClipScreenshotToClipboard", true),
            clip_connect_latest_only: read_bool(map, "ClipConnectLatestOnly", true),
            silent_start: read_bool(map, "SilentStart", false),
            // 托盘图标是否显示：默认显示，可通过设置项关闭
            show_tray_icon: read_bool(map, "ShowTrayIcon", true),
            hotkey_show: read_string(map, "HotkeyShow")
                .unwrap_or_else(|| DEFAULT_HOTKEY_SHOW.to_string()),
            hotkey_toggle_sync: read_string(map, "HotkeyToggleSync")
                .unwrap_or_else(|| DEFAULT_HOTKEY_TOGGLE_SYNC.to_string()),
        }
    }

    pub fn snapshot(&self) -> SettingsSnapshot {
        let inner = self.inner.lock().expect("settings lock poisoned");
        Self::snapshot_from(&inner.map, &inner)
    }

    /// 读取额外自定义字符串配置（如界面主题偏好），C# 版会忽略未知键。
    pub fn get_string(&self, key: &str) -> Option<String> {
        read_string(&self.inner.lock().expect("settings lock poisoned").map, key)
    }

    /// 读取额外自定义布尔配置，键不存在时返回 `default`。
    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        read_bool(&self.inner.lock().expect("settings lock poisoned").map, key, default)
    }

    pub fn update<F>(&self, f: F) -> Result<SettingsSnapshot, String>
    where
        F: FnOnce(&mut Map<String, Value>),
    {
        let mut guard = self.inner.lock().expect("settings lock poisoned");
        let mut next_map = guard.map.clone();
        f(&mut next_map);
        write_map_atomic(&self.path, &next_map)?;
        guard.map = next_map;
        Self::refresh_cache(&mut guard);
        Ok(Self::snapshot_from(&guard.map, &guard))
    }

    pub fn pair_secret(&self) -> Option<[u8; 15]> {
        self.inner
            .lock()
            .expect("settings lock poisoned")
            .cached_secret
    }

    pub fn set_pair_secret(&self, secret: &[u8; 15]) -> Result<SettingsSnapshot, String> {
        let enc = dpapi_protect(secret)?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(enc);
        self.update(|m| {
            m.insert("ClipPairProtected".into(), Value::String(b64));
        })
    }

    pub fn clear_pair(&self) -> Result<SettingsSnapshot, String> {
        self.update(|m| {
            m.remove("ClipPairProtected");
        })
    }

    pub fn pairing_code(&self) -> Option<String> {
        self.pair_secret()
            .and_then(|s| crypto::format_pairing_code(&s).ok())
    }

    pub fn set_bool(&self, key: &str, value: bool) -> Result<SettingsSnapshot, String> {
        self.update(|m| {
            m.insert(key.to_string(), Value::Bool(value));
        })
    }

    pub fn toggle_bool(&self, key: &str) -> Result<(SettingsSnapshot, bool), String> {
        let mut new_val = false;
        let snap = self.update(|m| {
            new_val = !read_bool(m, key, true);
            m.insert(key.to_string(), Value::Bool(new_val));
        })?;
        Ok((snap, new_val))
    }
}

fn load_map(path: &Path) -> Map<String, Value> {
    for attempt in 0..3 {
        match fs::read_to_string(path) {
            Ok(text) if text.trim().is_empty() => return Map::new(),
            Ok(text) => match serde_json::from_str::<Map<String, Value>>(&text) {
                Ok(map) => return map,
                Err(_) => {
                    // 解析失败备份为 .broken，避免覆盖用户数据
                    let broken = path.with_extension("json.broken");
                    let _ = fs::rename(path, broken);
                    return Map::new();
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Map::new(),
            Err(_) => {
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(30));
                }
            }
        }
    }
    Map::new()
}

fn write_map_atomic(path: &Path, map: &Map<String, Value>) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(&Value::Object(map.clone()))
        .map_err(|e| format!("serialize settings failed: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    for attempt in 0..3 {
        fs::write(&tmp, &data).map_err(|e| format!("write settings tmp failed: {e}"))?;
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 2 => thread::sleep(Duration::from_millis(30)),
            Err(e) => {
                // 兜底：先复制覆盖再清理 tmp
                if fs::copy(&tmp, path).is_ok() {
                    let _ = fs::remove_file(&tmp);
                    return Ok(());
                }
                return Err(format!("replace settings.json failed: {e}"));
            }
        }
    }
    Ok(())
}

// ===================== 快捷键格式互转（C# "Ctrl+Alt+S" <-> CPUI Shortcut） =====================

fn named_key_text(k: Key) -> Option<&'static str> {
    Some(match k {
        Key::Space => "Space",
        Key::Enter => "Enter",
        Key::Tab => "Tab",
        Key::Backspace => "Backspace",
        Key::Delete => "Delete",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::Up => "Up",
        Key::Down => "Down",
        Key::Left => "Left",
        Key::Right => "Right",
        Key::Escape => "Esc",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        _ => return None,
    })
}

pub fn shortcut_to_csharp(s: &Shortcut) -> String {
    let mut out = String::new();
    if s.mods.ctrl {
        out.push_str("Ctrl+");
    }
    if s.mods.alt {
        out.push_str("Alt+");
    }
    if s.mods.shift {
        out.push_str("Shift+");
    }
    match s.key {
        KeyCode::Char(c) => {
            if c.is_ascii_alphabetic() {
                out.push(c.to_ascii_uppercase());
            } else if !c.is_whitespace() {
                out.push(c);
            } else {
                out.push_str("Space");
            }
        }
        KeyCode::Named(k) => out.push_str(named_key_text(k).unwrap_or("V")),
    }
    out
}

fn parse_key_part(part: &str) -> Option<KeyCode> {
    let lower = part.to_ascii_lowercase();
    if lower.chars().count() == 1 {
        let ch = lower.chars().next()?;
        let allowed = ch.is_ascii_alphanumeric() || matches!(ch, '`' | '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/');
        if allowed {
            return Some(KeyCode::Char(ch));
        }
    }
    let k = match lower.as_str() {
        "space" => Key::Space,
        "enter" | "return" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "insert" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "prior" => Key::PageUp,
        "pagedown" | "next" => Key::PageDown,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "escape" | "esc" => Key::Escape,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => return None,
    };
    Some(KeyCode::Named(k))
}

/// 解析 C# 格式快捷键（如 "Alt+V"、"Ctrl+Alt+S"）为 CPUI Shortcut。
/// 要求至少一个修饰键（Ctrl / Alt / Shift）+ 一个主键。
pub fn parse_hotkey_text(text: &str) -> Result<Shortcut, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("快捷键不能为空".into());
    }
    // 处理 "-" 作为主键时（例如 "Ctrl+-"）的特殊拆分
    let parts: Vec<&str> = if let Some(head) = trimmed.strip_suffix("+-") {
        head.split('+').chain(std::iter::once("-")).collect()
    } else {
        trimmed.split('+').collect()
    };
    if parts.len() < 2 {
        return Err("请至少包含一个修饰键（Ctrl / Alt / Shift）".into());
    }
    let mut mods = Mods {
        cmd: false,
        ctrl: false,
        alt: false,
        shift: false,
    };
    for p in &parts[..parts.len() - 1] {
        match p.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.ctrl = true,
            "alt" => mods.alt = true,
            "shift" => mods.shift = true,
            "win" | "windows" | "cmd" | "meta" => {
                return Err("Windows 全局热键暂不支持 Win 键，请用 Ctrl / Alt / Shift".into());
            }
            _ => return Err(format!("无法识别的修饰键：{}", p.trim())),
        }
    }
    if !(mods.ctrl || mods.alt || mods.shift) {
        return Err("至少需要一个 Ctrl / Alt / Shift 修饰键".into());
    }
    let key_part = parts[parts.len() - 1].trim();
    if key_part.is_empty() {
        return Err("缺少主键".into());
    }
    let Some(key) = parse_key_part(key_part) else {
        return Err(format!("不支持的主键：{key_part}（支持字母、数字、常用符号、方向键、F1–F12 等）"));
    };
    Ok(Shortcut { mods, key })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ifboard_rs_test_{}_{}", tag, std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    #[test]
    fn hotkey_roundtrip_and_rejects() {
        let s = parse_hotkey_text("Alt+V").unwrap();
        assert_eq!(shortcut_to_csharp(&s), "Alt+V");
        assert_eq!(s.to_text().as_deref(), Some("alt-v"));
        let s2 = parse_hotkey_text("Ctrl+Alt+S").unwrap();
        assert_eq!(shortcut_to_csharp(&s2), "Ctrl+Alt+S");
        assert_eq!(s2.to_text().as_deref(), Some("mod-alt-s")); // CPUI to_text 在 Windows 用 mod 表示 Ctrl
        assert_eq!(shortcut_to_csharp(&parse_hotkey_text("Ctrl+-").unwrap()), "Ctrl+-");
        assert_eq!(shortcut_to_csharp(&parse_hotkey_text("Ctrl+Shift+PageUp").unwrap()), "Ctrl+Shift+PageUp");
        assert!(parse_hotkey_text("V").is_err());
        assert!(parse_hotkey_text("Super+V").is_err());
        assert!(parse_hotkey_text("Win+V").is_err());
        assert!(parse_hotkey_text("Ctrl+UnknownKey").is_err());
    }

    #[test]
    fn settings_preserves_foreign_fields_and_dpapi() {
        let path = temp_path("preserve");
        fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "ClipSyncDeviceId": "pcabcdef1234",
                "ClipboardSyncEnabled": false,
                "ClipConnectLatestOnly": false,
                "SomeUnknownIfboardField": { "keep": 42 },
                "SyncWordbookEnabled": true
            }))
            .unwrap(),
        )
        .unwrap();
        let store = SettingsStore::open(path.clone()).unwrap();
        let snap = store.snapshot();
        assert_eq!(snap.device_id, "pcabcdef1234");
        assert!(!snap.clipboard_sync_enabled); // 尊重已保存 false
        assert!(!snap.clip_connect_latest_only);
        assert!(snap.clip_screenshot_to_clipboard); // 缺省 true
        assert!(!snap.has_pair);

        let secret = crypto::generate_secret();
        store.set_pair_secret(&secret).unwrap();
        let after = store.snapshot();
        assert!(after.has_pair);
        assert!(after.clip_sync_active() == false); // 因 ClipboardSyncEnabled 为 false
        assert_eq!(store.pair_secret(), Some(secret));
        assert_eq!(store.pairing_code(), crypto::format_pairing_code(&secret).ok());

        // 验证写回后其他字段原样保留
        let text = fs::read_to_string(&path).unwrap();
        let val: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(val["SomeUnknownIfboardField"]["keep"], json!(42));
        assert_eq!(val["SyncWordbookEnabled"], json!(true));
        assert!(val["ClipPairProtected"].as_str().unwrap().len() > 20);

        // 重开后仍能解出配对密钥，证明 DPAPI 持久化互通
        let store2 = SettingsStore::open(path.clone()).unwrap();
        assert_eq!(store2.pair_secret(), Some(secret));

        store.clear_pair().unwrap();
        assert!(!store.snapshot().has_pair);
        assert!(store.pair_secret().is_none());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn fresh_settings_defaults_sync_enabled() {
        let path = temp_path("fresh");
        let store = SettingsStore::open(path.clone()).unwrap();
        let snap = store.snapshot();
        assert!(snap.clipboard_sync_enabled);
        assert!(snap.clip_screenshot_to_clipboard);
        assert!(snap.clip_connect_latest_only);
        assert_eq!(snap.device_id.len(), 12);
        assert!(snap.device_id.starts_with("pc"));
        assert!(!snap.clip_sync_active()); // 未配对
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
