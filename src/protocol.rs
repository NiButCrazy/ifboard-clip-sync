use serde_json::{Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::crypto;

pub const TCP_PORT: u16 = 47321;
pub const UDP_PORT: u16 = 47322;
pub const MULTICAST_GROUP: &str = "239.255.73.21";
pub const MAX_FRAME: usize = 24 * 1024 * 1024;
pub const MAX_LAN_ITEM: usize = 16 * 1024 * 1024;
pub const MAX_FILES_PER_COPY: usize = 5;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame too large or too small: {0}")]
    BadFrameSize(usize),
    #[error("message decode failed")]
    BadMessage,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 16 个字符的小写 hex 内容编号
pub fn new_id() -> String {
    crypto::hex_lower(&crypto::random_bytes::<8>())
}

#[derive(Debug, Clone)]
pub struct ClipMessage {
    pub header: Map<String, Value>,
    pub body: Vec<u8>,
}

impl ClipMessage {
    pub fn new(op: &str, body: Vec<u8>) -> Self {
        let mut header = Map::new();
        header.insert("op".into(), Value::String(op.to_string()));
        Self { header, body }
    }

    pub fn with_field(mut self, key: &str, value: Value) -> Self {
        self.header.insert(key.to_string(), value);
        self
    }

    pub fn with_str(self, key: &str, value: &str) -> Self {
        self.with_field(key, Value::String(value.to_string()))
    }

    pub fn op(&self) -> &str {
        self.str("op").unwrap_or("")
    }

    /// 仅字符串值返回 Some；null / 数字 / bool / 缺失均返回 None
    pub fn str<'a>(&'a self, key: &str) -> Option<&'a str> {
        self.header.get(key).and_then(|v| v.as_str())
    }

    /// 仅整数数字返回该值，其他类型或缺失返回 0
    pub fn long(&self, key: &str) -> i64 {
        self.header.get(key).and_then(|v| v.as_i64()).unwrap_or(0)
    }

    pub fn encode(&self) -> Vec<u8> {
        let head = serde_json::to_vec(&Value::Object(self.header.clone())).unwrap_or_default();
        let mut out = Vec::with_capacity(head.len() + 1 + self.body.len());
        out.extend_from_slice(&head);
        out.push(b'\n');
        out.extend_from_slice(&self.body);
        out
    }

    pub fn decode(plain: &[u8]) -> Result<Self, ProtocolError> {
        let Some(nl) = plain.iter().position(|&b| b == b'\n') else {
            return Err(ProtocolError::BadMessage);
        };
        if nl == 0 {
            return Err(ProtocolError::BadMessage);
        }
        let val: Value =
            serde_json::from_slice(&plain[..nl]).map_err(|_| ProtocolError::BadMessage)?;
        let Value::Object(header) = val else {
            return Err(ProtocolError::BadMessage);
        };
        Ok(Self {
            header,
            body: plain[nl + 1..].to_vec(),
        })
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    plain_len: usize,
    sealed: &[u8],
) -> Result<(), ProtocolError> {
    let len = sealed.len();
    writer.write_u32(len as u32).await?;
    writer.write_all(sealed).await?;
    writer.flush().await?;
    let _ = plain_len;
    Ok(())
}

/// 读取 4 字节大端长度前缀 + 完整负载，支持最大长度限制与精确长度限制
pub async fn read_raw_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    min_len: usize,
    max_len: usize,
    exact_len: Option<usize>,
) -> Result<Vec<u8>, ProtocolError> {
    let len = reader.read_u32().await? as usize;
    if len < min_len || len > max_len || exact_len.is_some_and(|e| e != len) {
        return Err(ProtocolError::BadFrameSize(len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipItem {
    pub id: String,
    pub mime: String,
    pub data: Vec<u8>,
    pub ts: i64,
    pub from: String,
    pub name: Option<String>,
    pub file: Option<String>,
    pub hist: bool,
}

impl ClipItem {
    pub fn op_str(&self) -> &'static str {
        if self.hist { "hist" } else { "clip" }
    }
}

pub fn safe_file_name(raw: &str) -> String {
    let norm = raw.replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim_end_matches(['.', ' ']);
    let limited: String = trimmed.chars().take(120).collect();
    if limited.is_empty() {
        "file".to_string()
    } else {
        limited
    }
}

pub fn mime_of_file(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    if !lower.contains('.') {
        return "application/octet-stream";
    }
    match ext {
        "txt" | "log" | "md" => "text/plain",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "apk" => "application/vnd.android.package-archive",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_roundtrip_and_strict_types() {
        let body = b"binary\nbody\x00\xff".to_vec();
        let m = ClipMessage::new("hist", body.clone())
            .with_str("id", "abc123")
            .with_field("ts", Value::from(1735000000123i64))
            .with_field("quiet", Value::from(1))
            .with_field("badnum", Value::String("7".into()))
            .with_field("file", Value::Null);
        let dec = ClipMessage::decode(&m.encode()).unwrap();
        assert_eq!(dec.op(), "hist");
        assert_eq!(dec.body, body);
        assert_eq!(dec.long("ts"), 1735000000123);
        assert_eq!(dec.long("quiet"), 1);
        assert_eq!(dec.long("badnum"), 0);
        assert_eq!(dec.long("missing"), 0);
        assert_eq!(dec.str("file"), None);
        assert!(ClipMessage::decode(b"no newline").is_err());
        assert!(ClipMessage::decode(b"\n{}").is_err());
    }

    #[test]
    fn safe_filename_and_mime() {
        assert_eq!(safe_file_name("C:\\Users\\a\\..\\test.png"), "test.png");
        assert_eq!(safe_file_name("../../..\\..."), "file");
        assert_eq!(safe_file_name(" .hidden.png. "), "hidden.png");
        assert_eq!(safe_file_name("a<b>c:d?.txt"), "a_b_c_d_.txt");
        assert_eq!(mime_of_file("foo.JPG"), "image/jpeg");
        assert_eq!(mime_of_file("README.md"), "text/plain");
        assert_eq!(mime_of_file("unknown.xyz"), "application/octet-stream");
    }
}
