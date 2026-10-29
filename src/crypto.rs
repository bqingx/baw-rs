use aes_gcm::{
    aead::{consts::U16, Aead, AeadInPlace, KeyInit},
    AesGcm, Nonce, Tag,
};
use base64::{
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL},
    Engine,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::CStr,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};
use zeroize::Zeroizing;

type Aes256Gcm16 = AesGcm<aes::Aes256, U16>;
const SALT_PREFIX: &str = "baw-agentic-wallet-v1";
const PBKDF2_ITERS: u32 = 100_000;

#[derive(Clone)]
pub struct SessionData {
    pub client_id: String,
    pub session_id: Zeroizing<String>,
}

impl SessionData {
    pub fn empty() -> Self {
        Self {
            client_id: random_uuid_v4(),
            session_id: Zeroizing::new(String::new()),
        }
    }
}

/// Official `baw 1.13.1` instance precedence:
/// `BINANCE_INSTANCE_ID` -> first non-internal IPv4 MAC (!= 00:00:00:00:00:00) -> OS username.
pub fn resolve_instance_id() -> String {
    if let Ok(v) = std::env::var("BINANCE_INSTANCE_ID") {
        if !v.is_empty() {
            return v;
        }
    }
    first_non_internal_ipv4_mac().unwrap_or_else(current_username)
}

pub fn first_non_internal_ipv4_mac() -> Option<String> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return None;
    }
    let (mut macs, mut v4) = (HashMap::new(), Vec::new());
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
            if let Ok(name) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() {
                let fam = unsafe { (*ifa.ifa_addr).sa_family } as i32;
                let lo = (ifa.ifa_flags as i32 & libc::IFF_LOOPBACK) != 0;
                if fam == libc::AF_PACKET {
                    let sll = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_ll) };
                    if sll.sll_halen == 6 {
                        let a = sll.sll_addr;
                        macs.insert(
                            name.to_owned(),
                            format!(
                                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                                a[0], a[1], a[2], a[3], a[4], a[5]
                            ),
                        );
                    }
                } else if fam == libc::AF_INET && !lo {
                    v4.push(name.to_owned());
                }
            }
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(ifap) };
    v4.into_iter().find_map(|n| {
        macs.get(&n)
            .filter(|m| m.as_str() != "00:00:00:00:00:00")
            .cloned()
    })
}

pub fn current_username() -> String {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let mut buf = vec![0 as libc::c_char; 4096];
    let rc = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut res,
        )
    };
    if rc == 0 && !res.is_null() && !pwd.pw_name.is_null() {
        if let Ok(s) = unsafe { CStr::from_ptr(pwd.pw_name) }.to_str() {
            if !s.is_empty() {
                return s.to_owned();
            }
        }
    }
    std::env::var("USER").unwrap_or_else(|_| "root".into())
}

pub fn system_info() -> (String, String) {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } == 0 {
        let s = |b: &[libc::c_char]| {
            unsafe { CStr::from_ptr(b.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        };
        (
            format!("{} {}", s(&uts.sysname), s(&uts.release)),
            s(&uts.nodename),
        )
    } else {
        ("Linux 6.0.0".into(), "localhost".into())
    }
}

pub fn derive_key(instance: &str) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    let salt = Zeroizing::new(format!("{SALT_PREFIX}:{instance}"));
    pbkdf2::pbkdf2_hmac::<Sha256>(
        instance.as_bytes(),
        salt.as_bytes(),
        PBKDF2_ITERS,
        &mut *key,
    );
    key
}

pub fn encrypt(plaintext: &str, key: &[u8; 32]) -> Result<String, String> {
    let cipher = Aes256Gcm16::new_from_slice(key).map_err(|_| "invalid key")?;
    let mut iv = [0u8; 16];
    OsRng.fill_bytes(&mut iv);
    let ct = cipher
        .encrypt(Nonce::<U16>::from_slice(&iv), plaintext.as_bytes())
        .map_err(|_| "encrypt failed")?;
    let mut out = Vec::with_capacity(16 + ct.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&ct);
    Ok(B64.encode(out))
}

pub fn decrypt(encoded: &str, key: &[u8; 32]) -> Result<Zeroizing<String>, String> {
    let raw = Zeroizing::new(B64.decode(encoded).map_err(|_| "invalid base64")?);
    if raw.len() < 32 {
        return Err("payload too short".into());
    }
    let split = raw.len() - 16;
    let mut buf = Zeroizing::new(raw[16..split].to_vec());
    let cipher = Aes256Gcm16::new_from_slice(key).map_err(|_| "invalid key")?;
    cipher
        .decrypt_in_place_detached(
            Nonce::<U16>::from_slice(&raw[..16]),
            b"",
            &mut buf,
            Tag::from_slice(&raw[split..]),
        )
        .map_err(|_| "decryption auth failed")?;
    Ok(Zeroizing::new(
        std::str::from_utf8(&buf)
            .map_err(|_| "invalid UTF-8")?
            .to_owned(),
    ))
}

pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_uuid_v4() -> String {
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex_bytes(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub fn random_trace_id() -> String {
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    hex_bytes(&b)
}

pub fn pkce_pair() -> (Zeroizing<String>, String) {
    let mut raw = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(&mut *raw);
    let verifier = Zeroizing::new(B64URL.encode(*raw));
    let challenge = B64URL.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

pub fn hmac_sha256_b64(key: &[u8], msg: &[u8]) -> String {
    let mut blk = Zeroizing::new([0u8; 64]);
    if key.len() > 64 {
        blk[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        blk[..key.len()].copy_from_slice(key);
    }
    let (mut ip, mut op) = (Zeroizing::new([0x36u8; 64]), Zeroizing::new([0x5cu8; 64]));
    for i in 0..64 {
        ip[i] ^= blk[i];
        op[i] ^= blk[i];
    }
    let mut h1 = Sha256::new();
    h1.update(&ip[..]);
    h1.update(msg);
    let mut h2 = Sha256::new();
    h2.update(&op[..]);
    h2.update(h1.finalize());
    B64.encode(h2.finalize())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredSession {
    #[serde(default)]
    client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
}

pub fn load_session_file(path: &Path, key: &[u8; 32]) -> Result<SessionData, String> {
    let bytes = Zeroizing::new(fs::read(path).map_err(|e| format!("read session.json: {e}"))?);
    let stored: StoredSession =
        serde_json::from_slice(&bytes).map_err(|_| "invalid session.json")?;
    let client_id = if stored.client_id.is_empty() {
        random_uuid_v4()
    } else if is_uuid(&stored.client_id) {
        stored.client_id
    } else {
        let dec = decrypt(&stored.client_id, key)?;
        if !is_uuid(&dec) {
            return Err("invalid decrypted clientId".into());
        }
        dec.to_string()
    };
    let session_id = match stored.session_id.as_deref() {
        None | Some("") => Zeroizing::new(String::new()),
        Some(enc) => decrypt(enc, key)?,
    };
    if !session_id.is_empty() && !is_valid_header_token(&session_id) {
        return Err("invalid sessionId characters".into());
    }
    Ok(SessionData {
        client_id,
        session_id,
    })
}

pub fn save_session_file_atomic(
    dir: &Path,
    client_id: &str,
    session_id: Option<&str>,
    key: &[u8; 32],
) -> Result<(), String> {
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|e| format!("create profile dir: {e}"))?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let payload = StoredSession {
        client_id: encrypt(client_id, key)?,
        session_id: session_id
            .filter(|s| !s.is_empty())
            .map(|s| encrypt(s, key))
            .transpose()?,
    };
    let json = serde_json::to_string_pretty(&payload).map_err(|_| "serialize session failed")?;
    let tmp = dir.join(format!(".session.json.tmp.{}", random_trace_id()));
    let write_res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("open temp: {e}"))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("write temp: {e}"))?;
        f.sync_all().map_err(|e| format!("sync temp: {e}"))?;
        drop(f);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, dir.join("session.json"))
            .map_err(|e| format!("rename session.json: {e}"))?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

pub fn is_valid_header_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b) && b != b';')
}

pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    secrets.iter().fold(text.to_owned(), |acc, s| {
        if s.len() >= 4 {
            acc.replace(s, "[REDACTED]")
        } else {
            acc
        }
    })
}
