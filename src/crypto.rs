use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use hmac::{Hmac, Mac};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::ecdh::diffie_hellman;
use p256::{PublicKey, SecretKey};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

const PAIR_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const SECRET_LEN: usize = 15;
pub const PUB_LEN: usize = 65;
pub const A_LEN: usize = 85;
pub const B_LEN: usize = 117;
pub const K_LEN: usize = 36;
const SECURE_AAD: &[u8; 5] = b"IFBS3";
const TAG_LEN: usize = 16;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("invalid pairing secret length")]
    BadSecretLength,
    #[error("invalid pairing code")]
    BadPairingCode,
    #[error("invalid EC key or point")]
    BadKey,
    #[error("bad handshake frame")]
    BadFrame,
    #[error("handshake MAC mismatch")]
    MacMismatch,
    #[error("AEAD failure")]
    Aead,
}

pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac key len valid");
    for p in parts {
        mac.update(p);
    }
    mac.finalize().into_bytes().into()
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

pub fn hex_upper(bytes: &[u8]) -> String {
    hex_lower(bytes).to_ascii_uppercase()
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>, CryptoError> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err(CryptoError::BadSecretLength);
    }
    fn val(c: u8) -> Result<u8, CryptoError> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(CryptoError::BadSecretLength),
        }
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..b.len()).step_by(2) {
        out.push((val(b[i])? << 4) | val(b[i + 1])?);
    }
    Ok(out)
}

/// 非剪贴板内容哈希：SHA256( UTF8(mime + "\n") || data ) 的大写 hex
pub fn hash_of(mime: &str, data: &[u8]) -> String {
    let sep = b"\n";
    hex_upper(&sha256(&[mime.as_bytes(), sep, data]))
}

pub struct ClipSyncKeys {
    pub disc: [u8; 32],
    pub auth: [u8; 32],
    pub fp: String,
}

impl Drop for ClipSyncKeys {
    fn drop(&mut self) {
        self.disc.zeroize();
        self.auth.zeroize();
    }
}

impl ClipSyncKeys {
    pub fn from_secret(secret: &[u8]) -> Result<Self, CryptoError> {
        if secret.len() != SECRET_LEN {
            return Err(CryptoError::BadSecretLength);
        }
        let mut root = hmac_sha256(b"ifboard-pair-v3", &[secret]);
        let disc = hmac_sha256(&root, &[b"disc"]);
        let auth = hmac_sha256(&root, &[b"auth"]);
        let fp_full = hmac_sha256(&root, &[b"fp"]);
        root.zeroize();
        Ok(Self {
            disc,
            auth,
            fp: hex_lower(&fp_full[..4]),
        })
    }
}

pub fn generate_secret() -> [u8; 15] {
    use rand::RngCore;
    let mut s = [0u8; SECRET_LEN];
    rand::rngs::OsRng.fill_bytes(&mut s);
    s
}

pub fn format_pairing_code(secret: &[u8]) -> Result<String, CryptoError> {
    if secret.len() != SECRET_LEN {
        return Err(CryptoError::BadSecretLength);
    }
    let mut chars = String::with_capacity(24);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in secret {
        buf = (buf << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            chars.push(PAIR_ALPHABET[((buf >> bits) & 31) as usize] as char);
        }
        buf &= (1u32 << bits) - 1;
    }
    Ok(chars
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join("-"))
}

pub fn parse_pairing_code(input: &str) -> Option<[u8; 15]> {
    let mut norm: Vec<u8> = Vec::with_capacity(24);
    for c in input.chars() {
        if c.is_whitespace() || c == '-' {
            continue;
        }
        let uc = c.to_ascii_uppercase();
        let mapped = match uc {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        };
        if !mapped.is_ascii() {
            return None;
        }
        norm.push(mapped as u8);
    }
    if norm.len() != 24 {
        return None;
    }
    let mut out = [0u8; SECRET_LEN];
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut n = 0usize;
    for ch in norm {
        let pos = PAIR_ALPHABET.iter().position(|&x| x == ch)? as u32;
        buf = (buf << 5) | pos;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[n] = ((buf >> bits) & 0xff) as u8;
            n += 1;
            buf &= (1u32 << bits) - 1;
        }
    }
    if n == SECRET_LEN { Some(out) } else { None }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore;
    let mut b = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut b);
    b
}

pub fn generate_ec_key() -> SecretKey {
    SecretKey::random(&mut rand::rngs::OsRng)
}

pub fn secret_key_from_bytes(bytes: &[u8]) -> Result<SecretKey, CryptoError> {
    SecretKey::from_slice(bytes).map_err(|_| CryptoError::BadKey)
}

pub fn public_key_bytes(secret: &SecretKey) -> [u8; PUB_LEN] {
    let pk = secret.public_key();
    let enc = pk.to_encoded_point(false);
    let mut out = [0u8; PUB_LEN];
    out.copy_from_slice(enc.as_bytes());
    out
}

fn ecdh_raw(secret: &SecretKey, peer_pub: &[u8]) -> Result<[u8; 32], CryptoError> {
    if peer_pub.len() != PUB_LEN || peer_pub[0] != 4 {
        return Err(CryptoError::BadKey);
    }
    let pk = PublicKey::from_sec1_bytes(peer_pub).map_err(|_| CryptoError::BadKey)?;
    let shared = diffie_hellman(secret.to_nonzero_scalar(), pk.as_affine());
    let mut z = [0u8; 32];
    z.copy_from_slice(&shared.raw_secret_bytes());
    // z is used immediately by caller; helper derives keys and wipes z via caller
    let out = z;
    z.zeroize();
    Ok(out)
}

fn session_keys(auth: &[u8; 32], mut z: [u8; 32], a: &[u8], b: &[u8]) -> ([u8; 32], [u8; 32]) {
    let mut prk = hmac_sha256(auth, &[&z]);
    z.zeroize();
    let th = sha256(&[a, b]);
    let c2s = hmac_sha256(&prk, &[b"c2s", &th]);
    let s2c = hmac_sha256(&prk, &[b"s2c", &th]);
    prk.zeroize();
    (c2s, s2c)
}

/// 电脑（服务端 S）构造首帧 A（85 字节内容，不含 4 字节长度前缀）
pub fn server_build_a(secret: &SecretKey, ns: &[u8; 16]) -> Vec<u8> {
    let qs = public_key_bytes(secret);
    let mut a = Vec::with_capacity(A_LEN);
    a.extend_from_slice(b"IFS3");
    a.extend_from_slice(&qs);
    a.extend_from_slice(ns);
    a
}

/// 手机（客户端 C）收到 A 后校验并构造 B（117 字节内容）
pub fn client_build_b(
    client_secret: &SecretKey,
    auth: &[u8; 32],
    qc_override: Option<&[u8; 65]>,
    nc: &[u8; 16],
    a: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if a.len() != A_LEN || &a[..4] != b"IFS3" {
        return Err(CryptoError::BadFrame);
    }
    let qc = match qc_override {
        Some(q) => *q,
        None => public_key_bytes(client_secret),
    };
    let mut b = Vec::with_capacity(B_LEN);
    b.extend_from_slice(b"IFC3");
    b.extend_from_slice(&qc);
    b.extend_from_slice(nc);
    let mac_c = hmac_sha256(auth, &[b"C", a, &b[..]]);
    b.extend_from_slice(&mac_c);
    Ok(b)
}

/// 电脑（服务端 S）收到 B 后校验并产出 (K, c2s, s2c)；电脑发送用 s2c、接收用 c2s
pub fn server_accept_b(
    server_secret: &SecretKey,
    auth: &[u8; 32],
    a: &[u8],
    b: &[u8],
) -> Result<(Vec<u8>, [u8; 32], [u8; 32]), CryptoError> {
    if a.len() != A_LEN || b.len() != B_LEN || &b[..4] != b"IFC3" {
        return Err(CryptoError::BadFrame);
    }
    let expected_mac_c = hmac_sha256(auth, &[b"C", a, &b[..85]]);
    let ok: bool = expected_mac_c.as_slice().ct_eq(&b[85..117]).into();
    if !ok {
        return Err(CryptoError::MacMismatch);
    }
    let z = ecdh_raw(server_secret, &b[4..69])?;
    let mac_s = hmac_sha256(auth, &[b"S", a, b]);
    let mut k = Vec::with_capacity(K_LEN);
    k.extend_from_slice(b"IFK3");
    k.extend_from_slice(&mac_s);
    let (c2s, s2c) = session_keys(auth, z, a, b);
    Ok((k, c2s, s2c))
}

/// 手机（客户端 C）收到 K 后校验并返回 (c2s, s2c)；手机发送用 c2s、接收用 s2c
pub fn client_accept_k(
    client_secret: &SecretKey,
    auth: &[u8; 32],
    a: &[u8],
    b: &[u8],
    k: &[u8],
) -> Result<([u8; 32], [u8; 32]), CryptoError> {
    if k.len() != K_LEN || &k[..4] != b"IFK3" {
        return Err(CryptoError::BadFrame);
    }
    let expected = hmac_sha256(auth, &[b"S", a, b]);
    let ok: bool = expected.as_slice().ct_eq(&k[4..36]).into();
    if !ok {
        return Err(CryptoError::MacMismatch);
    }
    let z = ecdh_raw(client_secret, &a[4..69])?;
    Ok(session_keys(auth, z, a, b))
}

/// AES-256-GCM 会话信道，隐式计数器 nonce = 4B零 + u64_be(ctr)，AAD = "IFBS3"
pub struct SecureChannel {
    send_key: [u8; 32],
    recv_key: [u8; 32],
    send_ctr: u64,
    recv_ctr: u64,
}

impl Drop for SecureChannel {
    fn drop(&mut self) {
        self.send_key.zeroize();
        self.recv_key.zeroize();
    }
}

fn counter_nonce(ctr: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..12].copy_from_slice(&ctr.to_be_bytes());
    n
}

impl SecureChannel {
    pub fn new(send_key: [u8; 32], recv_key: [u8; 32]) -> Self {
        Self {
            send_key,
            recv_key,
            send_ctr: 0,
            recv_ctr: 0,
        }
    }

    /// 返回 ciphertext || tag(16)
    pub fn seal(&mut self, plain: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let cipher = Aes256Gcm::new_from_slice(&self.send_key).map_err(|_| CryptoError::Aead)?;
        let nonce = Nonce::from(counter_nonce(self.send_ctr));
        let mut buf = plain.to_vec();
        let tag = cipher
            .encrypt_in_place_detached(&nonce, SECURE_AAD, &mut buf)
            .map_err(|_| CryptoError::Aead)?;
        self.send_ctr += 1;
        let mut out = Vec::with_capacity(buf.len() + TAG_LEN);
        out.extend_from_slice(&buf);
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// 仅认证成功才递增接收计数器；失败返回 None 且计数器不变
    pub fn open(&mut self, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < TAG_LEN {
            return None;
        }
        let split = sealed.len() - TAG_LEN;
        let mut buf = sealed[..split].to_vec();
        let mut tag: Tag = Tag::default();
        tag.copy_from_slice(&sealed[split..]);
        let cipher = Aes256Gcm::new_from_slice(&self.recv_key).ok()?;
        let nonce = Nonce::from(counter_nonce(self.recv_ctr));
        cipher
            .decrypt_in_place_detached(&nonce, SECURE_AAD, &mut buf, &tag)
            .ok()?;
        self.recv_ctr += 1;
        Some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_a_pairing_and_keys() {
        let secret = hex_decode("00102030405060708090a0b0c0d0e0").unwrap();
        assert_eq!(secret.len(), 15);
        let code = format_pairing_code(&secret).unwrap();
        assert_eq!(code, "0082-0C20-A1G7-104G-M2RC-1M70");
        assert_eq!(parse_pairing_code(&code).unwrap(), secret.as_slice());
        // O→0、i/l→1、忽略空白与横线、大小写不敏感
        assert_eq!(
            parse_pairing_code("00820C20A1G7104GM2RC1M70").unwrap(),
            secret.as_slice()
        );
        let messy = code.replace('-', " ").to_lowercase().replace('0', "o").replace('1', "l");
        assert_eq!(parse_pairing_code(&messy).unwrap(), secret.as_slice());
        assert!(parse_pairing_code("U082-0C20-A1G7-104G-M2RC-1M70").is_none());

        let root = hmac_sha256(b"ifboard-pair-v3", &[&secret]);
        assert_eq!(
            hex_lower(&root),
            "746c94a5f2c13e6521fc0cfa18f32fe4d239f71b76f36d41d9a1872df5a3f23f"
        );
        let keys = ClipSyncKeys::from_secret(&secret).unwrap();
        assert_eq!(
            hex_lower(&keys.disc),
            "4ff82c17cd73a4949b09fd00ec9692bd634a1391736058d222a7519608ce15dc"
        );
        assert_eq!(
            hex_lower(&keys.auth),
            "745783f3f10b1208d8a147844900f03ae512b1258527a08ca974fd0e7cc5479a"
        );
        assert_eq!(keys.fp, "a5143143");
    }

    #[test]
    fn vector_c_and_d_handshake_and_channel() {
        let auth = hex_decode("745783f3f10b1208d8a147844900f03ae512b1258527a08ca974fd0e7cc5479a").unwrap();
        let auth: &[u8; 32] = auth.as_slice().try_into().unwrap();
        let priv_s = hex_decode("611d11a1b0a0581211b8b15174b34db06d95214dc3e09cd8d0a89a59c8cbcb2b").unwrap();
        let priv_c = hex_decode("24612437c6f3300c06e8862b911e0f4386aa0c30c14fc67ab53c5e856f35329e").unwrap();
        let sk_s = secret_key_from_bytes(&priv_s).unwrap();
        let sk_c = secret_key_from_bytes(&priv_c).unwrap();
        assert_eq!(
            hex_lower(&public_key_bytes(&sk_s)),
            "04625d03cc29cd40bc233071e83cb34880a3bd30b135107f7e517304baaddd0e590ac4efe80ba5a4668b756d422a2cac6ac0e7dc4481cbb56f77d0c54b17caf5ac"
        );
        assert_eq!(
            hex_lower(&public_key_bytes(&sk_c)),
            "045d6ea86b2926fe5397ec11d44980738fa3b09897db918280b0bb8d5ba22d765cb1a2a60890b96864a9d50f4f36d323c2fb56a710b7a2e72dfde80fc7ee980b0a"
        );
        let ns: [u8; 16] = hex_decode("a0a1a2a3a4a5a6a7a8a9aaabacadaeaf").unwrap().try_into().unwrap();
        let nc: [u8; 16] = hex_decode("b0b1b2b3b4b5b6b7b8b9babbbcbdbebf").unwrap().try_into().unwrap();
        let a = server_build_a(&sk_s, &ns);
        assert_eq!(
            hex_lower(&a),
            "4946533304625d03cc29cd40bc233071e83cb34880a3bd30b135107f7e517304baaddd0e590ac4efe80ba5a4668b756d422a2cac6ac0e7dc4481cbb56f77d0c54b17caf5aca0a1a2a3a4a5a6a7a8a9aaabacadaeaf"
        );
        let b = client_build_b(&sk_c, auth, None, &nc, &a).unwrap();
        assert_eq!(
            hex_lower(&b[85..117]),
            "7a8850788848d4818a03e1c8de18292093b28da271ce35fb635a2c0f7e6cbb06"
        );
        assert_eq!(
            hex_lower(&b),
            "49464333045d6ea86b2926fe5397ec11d44980738fa3b09897db918280b0bb8d5ba22d765cb1a2a60890b96864a9d50f4f36d323c2fb56a710b7a2e72dfde80fc7ee980b0ab0b1b2b3b4b5b6b7b8b9babbbcbdbebf7a8850788848d4818a03e1c8de18292093b28da271ce35fb635a2c0f7e6cbb06"
        );
        let (k, s_c2s, s_s2c) = server_accept_b(&sk_s, auth, &a, &b).unwrap();
        assert_eq!(
            hex_lower(&k),
            "49464b331fbaa978f6800a5eacd0928f4dbc1e6039c29df7257cd310b9b58485a8b60a47"
        );
        assert_eq!(
            hex_lower(&s_c2s),
            "8ea27a112fed933b1ebcf57482421ec8774612bca908c4d59bd6f351399b79fc"
        );
        assert_eq!(
            hex_lower(&s_s2c),
            "5acc401a2f7e583cae4b4954bbcaa23a6b9d7e82f3110ade5a2c90c491e89210"
        );
        let (c_c2s, c_s2c) = client_accept_k(&sk_c, auth, &a, &b, &k).unwrap();
        assert_eq!(c_c2s, s_c2s);
        assert_eq!(c_s2c, s_s2c);

        // 向量 D：SecureChannel 首帧
        let plain = b"{\"op\":\"hello\",\"s\":\"AAAAAAAAAAAAAAAAAAAAAA==\",\"from\":\"pc0123456789\",\"name\":\"PC\",\"plat\":\"windows\",\"ver\":2,\"hist\":1,\"pins\":null}\n";
        assert_eq!(plain.len(), 126);
        let mut ch_s = SecureChannel::new(s_s2c, s_c2s);
        let mut ch_c = SecureChannel::new(c_c2s, c_s2c);
        let sealed = ch_s.seal(plain).unwrap();
        let mut wire = Vec::with_capacity(4 + sealed.len());
        wire.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        wire.extend_from_slice(&sealed);
        assert_eq!(
            hex_lower(&wire),
            "0000008e1c2f5d9c3ba9bab9e13faa16c06ce4662acf4dca8f0d6f70f42bcd7686ef615192558b082ba61fb73998b0629a1529709c30632d01532cb68a4f642894788499684162dc97b2a458c2f732eebf6894f50d6d3251ccc3dce0e3003c3f58d68f6b56b89185fbd8bdc8141ccef43a7b15db65548e63528c881c37cc2e75ffc4a600304f498f47cb9883bfa3c5c03423"
        );
        // 篡改一个字节：open 必须失败且接收计数器不前进，随后用原帧仍能解开
        let mut tampered = wire[4..].to_vec();
        tampered[10] ^= 1;
        assert!(ch_c.open(&tampered).is_none());
        assert_eq!(ch_c.open(&wire[4..]).unwrap(), plain);

        // 坏 MAC_C 必须拒绝
        let mut bad_b = b.clone();
        bad_b[90] ^= 1;
        assert!(server_accept_b(&sk_s, auth, &a, &bad_b).is_err());
    }
}
