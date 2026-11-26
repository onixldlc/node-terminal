//! TLS without setup: a self-signed certificate made on first start and
//! kept next to the node token, covering this machine's names and IPs.
//!
//! Browsers don't trust such a certificate on their own. For a page you
//! accept it once; WebSockets can't show that prompt, so the frontend sends
//! people to `https://node:port/` once to accept it there. To avoid that,
//! pass a certificate from your own CA or a real one (`--tls-cert/--tls-key`).

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Identity {
    pub cert_pem: String,
    pub key_pem: String,
    /// SHA-256 of the certificate, as browsers show it (AB:CD:...).
    pub fingerprint: String,
    /// Host names and addresses the certificate is valid for.
    pub names: Vec<String>,
    /// This machine's current names and addresses the certificate doesn't
    /// cover (it was made before they appeared).
    pub uncovered: Vec<String>,
    pub cert_path: PathBuf,
    /// Made just now (as opposed to loaded).
    pub created: bool,
}

/// Loads `<dir>/<stem>-cert.pem` and `-key.pem`, or makes them for this
/// machine's names and addresses plus `required`.
///
/// A saved certificate is kept as long as it covers `required` (the names
/// asked for with --tls-name), even when the machine's addresses changed
/// since. Browsers trust a self-signed certificate one certificate at a
/// time, so a new one would mean accepting it again everywhere; and in a
/// container the address changes on every restart without anyone using it.
pub fn self_signed(dir: &Path, stem: &str, required: &[String]) -> Result<Identity, String> {
    let cert_path = dir.join(format!("{stem}-cert.pem"));
    let key_path = dir.join(format!("{stem}-key.pem"));
    let names_path = dir.join(format!("{stem}-cert.names"));
    let local = local_names(required);

    let saved = (
        std::fs::read_to_string(&cert_path),
        std::fs::read_to_string(&key_path),
        std::fs::read_to_string(&names_path),
    );
    let mut all: BTreeSet<String> = local.iter().cloned().collect();
    if let (Ok(cert_pem), Ok(key_pem), Ok(list)) = saved {
        let have: BTreeSet<String> = list.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
        if required.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).all(|n| have.contains(n)) {
            let fingerprint = fingerprint_pem(&cert_pem)?;
            let uncovered = local.into_iter().filter(|n| !have.contains(n)).collect();
            return Ok(Identity {
                cert_pem,
                key_pem,
                fingerprint,
                names: have.into_iter().collect(),
                uncovered,
                cert_path,
                created: false,
            });
        }
        all.extend(have);
    }

    let names: Vec<String> = all.into_iter().collect();
    let (cert_pem, key_pem) = generate(&names)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    write(&key_path, &key_pem, 0o600)?;
    write(&cert_path, &cert_pem, 0o644)?;
    write(&names_path, &(names.join("\n") + "\n"), 0o644)?;
    let fingerprint = fingerprint_pem(&cert_pem)?;
    Ok(Identity { cert_pem, key_pem, fingerprint, names, uncovered: Vec::new(), cert_path, created: true })
}

fn generate(names: &[String]) -> Result<(String, String), String> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
    let mut params = CertificateParams::new(names.to_vec()).map_err(|e| format!("certificate names: {e}"))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("web-terminal {}", names.first().map(String::as_str).unwrap_or("node")));
    dn.push(DnType::OrganizationName, "web-terminal (self-signed)");
    params.distinguished_name = dn;
    let year = 1970 + (SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) / 31_556_952) as i32;
    params.not_before = rcgen::date_time_ymd(year - 1, 1, 1);
    params.not_after = rcgen::date_time_ymd(year + 10, 1, 1);
    let key = KeyPair::generate().map_err(|e| format!("generating a key: {e}"))?;
    let cert = params.self_signed(&key).map_err(|e| format!("signing the certificate: {e}"))?;
    Ok((cert.pem(), key.serialize_pem()))
}

fn write(path: &Path, data: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, mode);
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(path)
        .and_then(|mut f| f.write_all(data.as_bytes()))
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

/// SHA-256 of the first certificate in a PEM file.
pub fn fingerprint_pem(pem: &str) -> Result<String, String> {
    let der = pem_to_der(pem).ok_or("no certificate in the PEM data")?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &der);
    Ok(digest.as_ref().iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"))
}

fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let start = pem.find("-----BEGIN CERTIFICATE-----")? + "-----BEGIN CERTIFICATE-----".len();
    let end = start + pem[start..].find("-----END CERTIFICATE-----")?;
    base64_decode(&pem[start..end])
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// This machine's names: its hostname, localhost, and the addresses of
/// its network interfaces (except IPv6 link-local ones), plus `extra`.
pub fn local_names(extra: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut add = |n: String| {
        if !n.is_empty() && !names.contains(&n) {
            names.push(n);
        }
    };
    for e in extra {
        add(e.trim().to_string());
    }
    add(hostname());
    add("localhost".into());
    add("127.0.0.1".into());
    add("::1".into());
    for ip in interface_addresses() {
        add(ip.to_string());
    }
    names
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for its length; we keep a NUL at the end.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

#[cfg(unix)]
fn interface_addresses() -> Vec<IpAddr> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a linked list we walk read-only and free once.
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let addr = (*cur).ifa_addr;
            if !addr.is_null() {
                match i32::from((*addr).sa_family) {
                    libc::AF_INET => {
                        let sin = &*(addr as *const libc::sockaddr_in);
                        out.push(IpAddr::from(u32::from_be(sin.sin_addr.s_addr).to_be_bytes()));
                    }
                    libc::AF_INET6 => {
                        let sin6 = &*(addr as *const libc::sockaddr_in6);
                        let ip = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                        if ip.segments()[0] & 0xffc0 != 0xfe80 {
                            out.push(IpAddr::V6(ip));
                        }
                    }
                    _ => {}
                }
            }
            cur = (*cur).ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

#[cfg(not(unix))]
fn interface_addresses() -> Vec<IpAddr> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_reuses_and_extends() {
        let dir = std::env::temp_dir().join(format!("terminal-tls-test-{}", std::process::id()));
        let a = self_signed(&dir, "t", &[]).unwrap();
        assert!(a.created);
        assert_eq!(a.fingerprint.len(), 32 * 3 - 1);
        assert!(a.names.contains(&"localhost".to_string()) && a.names.contains(&"127.0.0.1".to_string()));
        // Kept, even when the machine's addresses no longer match.
        std::fs::write(dir.join("t-cert.names"), "localhost\n127.0.0.1\n").unwrap();
        let b = self_signed(&dir, "t", &[]).unwrap();
        assert!(!b.created);
        assert_eq!(a.fingerprint, b.fingerprint);
        assert!(!b.uncovered.contains(&"localhost".to_string()));
        assert!(b.uncovered.contains(&"::1".to_string()));
        // A required name it lacks: a new one, for everything together.
        let c = self_signed(&dir, "t", &["10.1.2.3".to_string()]).unwrap();
        assert!(c.created);
        assert!(c.names.contains(&"localhost".to_string()) && c.names.contains(&"10.1.2.3".to_string()));
        assert_ne!(a.fingerprint, c.fingerprint);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn base64_works() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVs\nbG8h").unwrap(), b"hello!");
    }

    #[test]
    fn finds_some_names() {
        let n = local_names(&["example.lan".into()]);
        assert_eq!(n[0], "example.lan");
        assert!(n.contains(&"127.0.0.1".to_string()));
    }
}
