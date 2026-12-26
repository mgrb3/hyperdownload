//! What is done to a finished file: its SHA-256 checked when the caller knows it, and the "Mark of the Web" browsers put on their
//! downloads (the `Zone.Identifier` stream: zone 3, the internet, with the address it came from), which Defender, SmartScreen and
//! Office look at.

use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

pub fn sha256_of(path: &Path) -> std::io::Result<String> {
    sha256_of_cancellable(path, &|| false).map(|opt| opt.unwrap_or_default())
}

/// Computes SHA-256 of `path`, stopping early and returning `Ok(None)` if `cancelled()` becomes true.
pub fn sha256_of_cancellable(path: &Path, cancelled: &dyn Fn() -> bool) -> std::io::Result<Option<String>> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancelled() {
            return Ok(None);
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

/// The text of the `Zone.Identifier` stream for a file from `url` (reached from `referer`).
pub fn zone_text(url: &str, referer: Option<&str>) -> String {
    let mut s = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    // Strip control chars (CR/LF/NUL) to prevent INI line injection, and omit URLs carrying userinfo credentials.
    let clean = |u: &str| {
        if u.chars().any(|c| c.is_control()) {
            return None;
        }
        let has_userinfo = u.split_once("://").is_some_and(|(_, rest)| {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            authority.contains('@')
        });
        (!has_userinfo).then(|| u.to_string())
    };
    if let Some(r) = referer.and_then(clean) {
        s.push_str(&format!("ReferrerUrl={r}\r\n"));
    }
    if let Some(h) = clean(url) {
        s.push_str(&format!("HostUrl={h}\r\n"));
    }
    s
}

/// Writes the Mark of the Web (NTFS only; elsewhere there is nothing to write to, and nothing is said).
/// Retries briefly on Windows sharing violations (e.g. Defender scanning a freshly written file).
pub fn mark_of_the_web(path: &Path, url: &str, referer: Option<&str>) {
    write_zone_identifier(path, &zone_text(url, referer));
}

/// Writes an anonymous Mark of the Web (`ZoneId=3` only, omitting `HostUrl`/`ReferrerUrl`) for incognito downloads.
pub fn mark_of_the_web_anonymous(path: &Path) {
    write_zone_identifier(path, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

fn write_zone_identifier(path: &Path, text: &str) {
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        for attempt in 0..3u64 {
            match std::fs::write(&stream, text) {
                Ok(()) => return,
                Err(e) if attempt < 2 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32))) => {
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
                }
                Err(_) => return,
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, text);
    }
}

/// Mints a per-`(torrent_id, file_index)` scoped streaming token derived from `secret` via SHA-256.
pub fn scoped_stream_token(secret: &str, id: usize, file: usize) -> String {
    let mac = scoped_stream_mac(secret, id, file);
    format!("s1.{id}.{file}.{mac}")
}

/// Constant-time check that `candidate` is a valid scoped stream token for `(id, file)`.
pub fn verify_scoped_stream_token(secret: &str, id: usize, file: usize, candidate: &str) -> bool {
    let expected = scoped_stream_token(secret, id, file);
    if expected.len() != candidate.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(candidate.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn scoped_stream_mac(secret: &str, id: usize, file: usize) -> String {
    let mut h = Sha256::new();
    h.update(b"hd-stream-v1|");
    h.update(secret.as_bytes());
    h.update(b"|");
    h.update(id.to_string().as_bytes());
    h.update(b"|");
    h.update(file.to_string().as_bytes());
    let d = h.finalize();
    let mut out = String::with_capacity(32);
    for b in &d[..16] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_names_the_internet_zone_and_where_the_file_came_from() {
        let t = zone_text("https://example.com/a.zip", Some("https://example.com/page"));
        assert_eq!(t, "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://example.com/a.zip\r\n");
        // a link that carries a user name and password is not written down
        let t = zone_text("https://user:pass@example.com/a.zip", None);
        assert_eq!(t, "[ZoneTransfer]\r\nZoneId=3\r\n");
        // CRLF injection is refused, and `@` after `//` in the path does not look like credentials
        let t = zone_text("https://example.com/a\r\nZoneId=0", Some("https://example.com/p\nX=1"));
        assert_eq!(t, "[ZoneTransfer]\r\nZoneId=3\r\n");
        let t = zone_text("https://example.com/x//user@domain", None);
        assert!(t.contains("HostUrl=https://example.com/x//user@domain\r\n"));
    }

    #[test]
    fn a_files_sha256() {
        let p = std::env::temp_dir().join(format!("hd-sha-{}", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(sha256_of(&p).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = std::fs::remove_file(&p);
    }
}
