use subtle::ConstantTimeEq;

use crate::crypto::hmac_sha256;
use crate::protocol::{TCP_PORT, UDP_PORT};

const MAGIC_REQ: &[u8; 5] = b"IFBD3";
const MAGIC_REPLY: &[u8; 5] = b"IFBR3";

/// 构造手机侧 37 字节发现请求（测试与模拟手机端用）
pub fn build_discovery_request(disc: &[u8; 32], nonce: &[u8; 16]) -> Vec<u8> {
    let mac = hmac_sha256(disc, &[b"q", nonce]);
    let mut out = Vec::with_capacity(37);
    out.extend_from_slice(MAGIC_REQ);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&mac[..16]);
    out
}

/// 校验 37 字节请求，合法时返回其中的 16 字节 nonce，否则返回 None
pub fn verify_discovery_request(disc: &[u8; 32], packet: &[u8]) -> Option<[u8; 16]> {
    if packet.len() != 37 || &packet[..5] != MAGIC_REQ {
        return None;
    }
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&packet[5..21]);
    let expected = hmac_sha256(disc, &[b"q", &nonce]);
    let ok: bool = expected[..16].ct_eq(&packet[21..37]).into();
    if !ok {
        return None;
    }
    Some(nonce)
}

/// 构造 23 字节响应（单播回源地址与源端口）
pub fn build_discovery_reply(disc: &[u8; 32], nonce: &[u8; 16], port: u16) -> [u8; 23] {
    let mac = hmac_sha256(disc, &[b"r", nonce]);
    let mut out = [0u8; 23];
    out[..5].copy_from_slice(MAGIC_REPLY);
    out[5..21].copy_from_slice(&mac[..16]);
    out[21..23].copy_from_slice(&port.to_be_bytes());
    out
}

/// 校验响应报文是否匹配发出的 nonce，并返回端口号
pub fn parse_discovery_reply(disc: &[u8; 32], nonce: &[u8; 16], reply: &[u8]) -> Option<u16> {
    if reply.len() != 23 || &reply[..5] != MAGIC_REPLY {
        return None;
    }
    let expected = hmac_sha256(disc, &[b"r", nonce]);
    let ok: bool = expected[..16].ct_eq(&reply[5..21]).into();
    if !ok {
        return None;
    }
    Some(u16::from_be_bytes([reply[21], reply[22]]))
}

pub const fn default_tcp_port() -> u16 {
    TCP_PORT
}

pub const fn default_udp_port() -> u16 {
    UDP_PORT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::ClipSyncKeys;

    #[test]
    fn vector_b_udp_discovery() {
        let secret = crate::crypto::hex_decode("00102030405060708090a0b0c0d0e0").unwrap();
        let keys = ClipSyncKeys::from_secret(&secret).unwrap();
        let nonce: [u8; 16] = crate::crypto::hex_decode("000102030405060708090a0b0c0d0e0f")
            .unwrap()
            .try_into()
            .unwrap();
        let req = build_discovery_request(&keys.disc, &nonce);
        assert_eq!(
            crate::crypto::hex_lower(&req),
            "4946424433000102030405060708090a0b0c0d0e0fe779d39dd10788103127f8b2f938eaaa"
        );
        let verified = verify_discovery_request(&keys.disc, &req).unwrap();
        assert_eq!(verified, nonce);
        let reply = build_discovery_reply(&keys.disc, &verified, 47321);
        assert_eq!(
            crate::crypto::hex_lower(&reply),
            "494642523391098e15e32244aedd18ae678afb3dc9b8d9" // 47321 = 0xB8D9
        );
        assert_eq!(parse_discovery_reply(&keys.disc, &nonce, &reply), Some(47321));
        // 错一位即丢弃
        let mut bad = req.clone();
        bad[30] ^= 1;
        assert!(verify_discovery_request(&keys.disc, &bad).is_none());
        assert!(verify_discovery_request(&keys.disc, &req[..36]).is_none());
    }
}
