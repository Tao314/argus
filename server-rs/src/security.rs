//! Tokens, password hashing and centre-URL detection.
//! Mirrors server/security.py exactly: plaintext tokens are returned
//! once, only SHA-256 hashes are stored; passwords are
//! PBKDF2-HMAC-SHA256 in "pbkdf2$iterations$salt_hex$hash_hex" format,
//! mutually verifiable with the Python server.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;

pub const PBKDF2_ITERATIONS: u32 = 210_000;

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex(&digest)
}

pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let mut f = std::fs::File::open("/dev/urandom").expect("/dev/urandom");
    f.read_exact(&mut buf).expect("read /dev/urandom");
    buf
}

/// secrets.randbelow equivalent (rejection sampling).
pub fn rand_below(limit: u32) -> u32 {
    let zone = u32::MAX - (u32::MAX % limit);
    loop {
        let b = random_bytes(4);
        let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if v < zone {
            return v % limit;
        }
    }
}

pub fn new_agent_id() -> String {
    format!("agt_{}", hex(&random_bytes(8)))
}

const B64URL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// secrets.token_urlsafe(24): 24 random bytes, base64url, no padding.
pub fn new_token() -> String {
    let bytes = random_bytes(24);
    let mut out = String::with_capacity(32);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64URL[(n >> 18) as usize & 63] as char);
        out.push(B64URL[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(B64URL[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(B64URL[n as usize & 63] as char);
        }
    }
    out
}

/// secrets.token_hex(16)
pub fn new_public_token() -> String {
    hex(&random_bytes(16))
}

pub fn token_hash(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn token_matches(token: &str, stored_hash: &str) -> bool {
    if token.is_empty() || stored_hash.is_empty() {
        return false;
    }
    ct_eq(token_hash(token).as_bytes(), stored_hash.as_bytes())
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for b in key_block.iter() {
        inner.update([b ^ 0x36]);
    }
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    for b in key_block.iter() {
        outer.update([b ^ 0x5c]);
    }
    outer.update(inner_hash);
    outer.finalize().into()
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    // dkLen == hashLen (32), one block, same as hashlib.pbkdf2_hmac
    // with its default dklen for sha256.
    let mut msg = salt.to_vec();
    msg.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &msg);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for i in 0..32 {
            out[i] ^= u[i];
        }
    }
    out
}

pub fn hash_password(password: &str) -> String {
    let salt = random_bytes(16);
    let digest = pbkdf2_sha256(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    format!("pbkdf2${PBKDF2_ITERATIONS}${}${}", hex(&salt), hex(&digest))
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2" {
        return false;
    }
    let iterations: u32 = match parts[1].parse() {
        Ok(v) if v > 0 => v,
        _ => return false,
    };
    let salt = match unhex(parts[2]) {
        Some(v) => v,
        None => return false,
    };
    let digest = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
    ct_eq(hex(&digest).as_bytes(), parts[3].as_bytes())
}

/// Header lookup map (lower-cased names), built by the HTTP layer.
pub type Headers = HashMap<String, String>;

fn host_is_local(host: &str) -> bool {
    // Mirror _host_is_local: strip port/brackets, localhost or a
    // loopback/private/link-local IP counts as local.
    let h = host.trim().split(':').next().unwrap_or("").trim_matches(|c| c == '[' || c == ']').to_lowercase();
    if h.is_empty() || h == "localhost" {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unicast_link_local()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique-local
            }
        };
    }
    false
}

fn origin_from_header(value: &str) -> String {
    let v = value.trim();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = v.strip_prefix(scheme) {
            let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
            if !netloc.is_empty() {
                return format!("{scheme}{netloc}");
            }
            return String::new();
        }
    }
    String::new()
}

/// Centre's own public address, auto-detected from the request
/// (Host + X-Forwarded-Proto), falling back to Origin, then Referer,
/// when Host is only loopback/private. ARGUS_PUBLIC_URL overrides.
/// No domain is hard-coded. Mirrors public_centre_url().
pub fn public_centre_url(headers: Option<&Headers>) -> String {
    let override_url = std::env::var("ARGUS_PUBLIC_URL").unwrap_or_default();
    let override_url = override_url.trim().trim_end_matches('/');
    if !override_url.is_empty() {
        return override_url.to_string();
    }
    if let Some(h) = headers {
        let host = h.get("host").map(|s| s.trim()).unwrap_or("");
        if !host.is_empty() && !host_is_local(host) {
            let proto = h.get("x-forwarded-proto").map(|s| s.trim()).unwrap_or("");
            let scheme = proto.split(',').next().unwrap_or("").trim();
            // request.url.scheme is http here (plain listener behind nginx).
            let scheme = if scheme.is_empty() { "http" } else { scheme };
            return format!("{scheme}://{host}");
        }
        for name in ["origin", "referer"] {
            let origin = origin_from_header(h.get(name).map(|s| s.as_str()).unwrap_or(""));
            if !origin.is_empty() {
                return origin;
            }
        }
    }
    "http://127.0.0.1:7000".to_string()
}

pub fn install_command(agent_id: &str, token: &str, headers: Option<&Headers>) -> String {
    let base = public_centre_url(headers);
    format!("curl -fsSL {base}/install-sh.sh | sh -s -- --centre {base} {agent_id} {token}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    // centre-url tests mutate the process-wide ARGUS_PUBLIC_URL;
    // cargo runs tests in parallel threads, so serialize them.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn pbkdf2_matches_python_vector() {
        // hashlib.pbkdf2_hmac('sha256', b'password', bytes.fromhex('00112233445566778899aabbccddeeff'), 210000).hex()
        // computed with Python stdlib; guards cross-verification.
        let salt = unhex("00112233445566778899aabbccddeeff").unwrap();
        let digest = pbkdf2_sha256(b"password", &salt, 210_000);
        assert_eq!(
            hex(&digest),
            "89b803223cf706b354f80af12687a7148cb0b0ccc4b282a29916352f6e330d67"
        );
        // Round-trip + format, and a low-iteration stored value verifies.
        let stored = hash_password("correct horse battery staple");
        assert!(stored.starts_with("pbkdf2$210000$"));
        assert!(verify_password("correct horse battery staple", &stored));
        assert!(!verify_password("wrong", &stored));
        assert!(!verify_password("x", "garbage"));
    }

    #[test]
    fn token_shapes() {
        assert_eq!(new_token().len(), 32);
        assert!(new_agent_id().starts_with("agt_"));
        assert_eq!(new_agent_id().len(), 20);
        assert_eq!(new_public_token().len(), 32);
        let t = new_token();
        assert!(token_matches(&t, &token_hash(&t)));
        assert!(!token_matches(&t, &token_hash("other")));
        assert!(!token_matches("", &token_hash(&t)));
    }

    #[test]
    fn centre_url_fallbacks() {
        let _guard = env_lock();
        std::env::remove_var("ARGUS_PUBLIC_URL");
        let mut h = Headers::new();
        h.insert("host".into(), "argus.example.top".into());
        h.insert("x-forwarded-proto".into(), "https".into());
        assert_eq!(public_centre_url(Some(&h)), "https://argus.example.top");
        // Local Host -> Origin fallback, path stripped.
        let mut h2 = Headers::new();
        h2.insert("host".into(), "127.0.0.1:7000".into());
        h2.insert("origin".into(), "https://argus.example.top/some/page".into());
        assert_eq!(public_centre_url(Some(&h2)), "https://argus.example.top");
        // Local Host, no Origin -> Referer.
        let mut h3 = Headers::new();
        h3.insert("host".into(), "192.168.1.2".into());
        h3.insert("referer".into(), "http://example.top:8443/x?y=1".into());
        assert_eq!(public_centre_url(Some(&h3)), "http://example.top:8443");
        assert_eq!(public_centre_url(None), "http://127.0.0.1:7000");
    }

    #[test]
    fn install_fallback_localhost_and_port_hosts() {
        // Port of tests/test_install_command.py localhost / port cases:
        // a localhost or private Host (with or without port) is local,
        // so the install base comes from Origin; a real Host keeps
        // its port and still wins over Origin.
        let _guard = env_lock();
        std::env::remove_var("ARGUS_PUBLIC_URL");
        let domain = "https://argus.example.top";
        for host in ["localhost", "localhost:7000", "LOCALHOST:7000"] {
            let h = headers(&[("host", host), ("origin", domain)]);
            assert_eq!(public_centre_url(Some(&h)), domain, "host {host}");
        }
        // Private Host with a port falls back the same way.
        let h = headers(&[("host", "192.168.1.10:7000"), ("origin", domain)]);
        assert_eq!(public_centre_url(Some(&h)), domain);
        let h = headers(&[("host", "10.0.0.5"), ("origin", domain)]);
        assert_eq!(public_centre_url(Some(&h)), domain);
        // localhost with only a Referer (fragment stripped).
        let h = headers(&[
            ("host", "localhost:7000"),
            ("referer", "https://argus.example.top/#overview"),
        ]);
        assert_eq!(public_centre_url(Some(&h)), domain);
        // Real Host with a port is preferred, port preserved, and
        // Origin does not override it.
        let h = headers(&[
            ("host", "argus.example.top:8443"),
            ("x-forwarded-proto", "https"),
            ("origin", "https://other.example.top"),
        ]);
        assert_eq!(public_centre_url(Some(&h)), "https://argus.example.top:8443");
        // The full install command carries the fallback base twice
        // and never the localhost the proxy showed the centre.
        let h = headers(&[("host", "localhost:7000"), ("origin", domain)]);
        let cmd = install_command("agt_test", "tok_test", Some(&h));
        assert_eq!(
            cmd,
            "curl -fsSL https://argus.example.top/install-sh.sh | sh -s -- \
             --centre https://argus.example.top agt_test tok_test"
        );
        assert!(!cmd.contains("localhost"));
    }

    #[test]
    fn install_fallback_rejects_javascript_origin() {
        // A non-http(s) Origin is unusable: it must never reach the
        // install command. The chain moves on to Referer, and with
        // nothing usable lands on the local default.
        let _guard = env_lock();
        std::env::remove_var("ARGUS_PUBLIC_URL");
        let h = headers(&[("host", "127.0.0.1"), ("origin", "javascript:alert(1)")]);
        assert_eq!(public_centre_url(Some(&h)), "http://127.0.0.1:7000");
        // javascript: Origin + valid Referer -> Referer wins.
        let h = headers(&[
            ("host", "localhost"),
            ("origin", "javascript:alert(1)"),
            ("referer", "https://argus.example.top/x?y=1#z"),
        ]);
        assert_eq!(public_centre_url(Some(&h)), "https://argus.example.top");
        // Other smuggled schemes / scheme-relative values likewise.
        for bad in ["data:text/html,hi", "//argus.example.top", "ftp://argus.example.top"] {
            let h = headers(&[("host", "127.0.0.1:7000"), ("origin", bad)]);
            assert_eq!(
                public_centre_url(Some(&h)),
                "http://127.0.0.1:7000",
                "origin {bad}"
            );
        }
        // Origin keeps only scheme + host[:port]: path/query/fragment
        // stripped, port preserved.
        let h = headers(&[
            ("host", "127.0.0.1"),
            ("origin", "https://argus.example.top:8443/x?y=1#z"),
        ]);
        assert_eq!(public_centre_url(Some(&h)), "https://argus.example.top:8443");
        // And the command built from a javascript: Origin is clean.
        let h = headers(&[("host", "127.0.0.1"), ("origin", "javascript:alert(1)")]);
        let cmd = install_command("agt_test", "tok_test", Some(&h));
        assert!(!cmd.contains("javascript"), "{cmd}");
        assert!(cmd.contains("http://127.0.0.1:7000/install-sh.sh"), "{cmd}");
    }
}
