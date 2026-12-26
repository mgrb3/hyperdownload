//! Native proxy configuration for HTTP/HTTPS downloads (System proxy via Windows Internet Settings + env vars,
//! Manual HTTP/SOCKS5 proxy with optional auth, or explicit Direct connection).
//!
//! Scope: applies to HTTP/HTTPS downloads (including parallel byte-range requests and redirects).
//! BitTorrent peer/tracker traffic uses `hd-torrent` (`librqbit`) separately and is not routed through this proxy.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    #[default]
    System,
    Manual,
    Direct,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub mode: ProxyMode,
    /// e.g. `http://127.0.0.1:7897` or `socks5h://127.0.0.1:7897` (bare `host:port` defaults to `http://`).
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Optional `;`-separated bypass patterns for Manual mode (supports `*`, `?`, `<local>`).
    #[serde(default)]
    pub bypass: String,
}

static ACTIVE_PROXY: LazyLock<Mutex<ProxyConfig>> = LazyLock::new(|| Mutex::new(ProxyConfig::default()));
static PROXY_GEN: AtomicU64 = AtomicU64::new(0);

/// Sets the active global proxy configuration for HTTP/HTTPS downloads. Takes effect immediately on subsequent requests/hops.
pub fn set_proxy(cfg: ProxyConfig) {
    *ACTIVE_PROXY.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
    PROXY_GEN.fetch_add(1, Ordering::Relaxed);
}

pub fn proxy() -> ProxyConfig {
    ACTIVE_PROXY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn proxy_gen() -> u64 {
    PROXY_GEN.load(Ordering::Relaxed)
}

/// Splits optional inline `user[:pass]@` userinfo from a proxy URL so credentials can be DPAPI-encrypted
/// instead of stored plaintext inside `url`.
pub fn split_url_credentials(raw: &str) -> (String, Option<String>, Option<String>) {
    let trimmed = raw.trim();
    let (has_scheme, scheme, rest) = match trimmed.split_once("://") {
        Some((s, r)) => (true, s, r),
        None => (false, "", trimmed),
    };
    let split_at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split_at);
    let Some((userinfo, host_only)) = authority.rsplit_once('@') else {
        return (trimmed.to_string(), None, None);
    };
    let (u_raw, p_raw) = match userinfo.split_once(':') {
        Some((u, p)) => (u, p),
        None => (userinfo, ""),
    };
    let user = (!u_raw.is_empty()).then(|| String::from_utf8(crate::names::percent_decode(u_raw)).unwrap_or_else(|_| u_raw.to_string()));
    let pass = (!p_raw.is_empty()).then(|| String::from_utf8(crate::names::percent_decode(p_raw)).unwrap_or_else(|_| p_raw.to_string()));
    let clean = if has_scheme {
        format!("{scheme}://{host_only}{tail}")
    } else {
        format!("{host_only}{tail}")
    };
    (clean, user, pass)
}

/// Strips any userinfo (`user:pass@`) from a proxy URL before displaying or logging it.
pub fn redact_proxy_url(raw: &str) -> String {
    split_url_credentials(raw).0
}

/// Normalizes a manual proxy URL (defaults bare `127.0.0.1:7897` to `http://127.0.0.1:7897`) and embeds
/// percent-encoded `username:password@` when provided.
pub fn build_proxy_url(raw: &str, username: Option<&str>, password: Option<&str>) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("proxy address is empty".into());
    }
    if trimmed.chars().any(char::is_control) || trimmed.contains(char::is_whitespace) {
        return Err("proxy address contains invalid characters".into());
    }
    let full = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let (scheme, rest) = full.split_once("://").ok_or_else(|| "invalid proxy URL".to_string())?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if !matches!(scheme_lc.as_str(), "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h") {
        return Err(format!("unsupported proxy scheme: {scheme}"));
    }
    let user = username.map(str::trim).filter(|s| !s.is_empty());
    let pass = password.filter(|s| !s.is_empty());
    if user.is_some() || pass.is_some() {
        // Strip any existing userinfo inside the authority only (before `/`, `?`, or `#`).
        let split_at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(split_at);
        let host_only = authority.rsplit('@').next().unwrap_or(authority);
        let enc_user = pct_encode(user.unwrap_or(""));
        let enc_pass = pct_encode(pass.unwrap_or(""));
        Ok(format!("{scheme_lc}://{enc_user}:{enc_pass}@{host_only}{tail}"))
    } else {
        Ok(format!("{scheme_lc}://{rest}"))
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Checks if `host` matches any entry in a Windows `ProxyOverride` string (`;`-separated, supports `<local>` and `*` wildcards).
pub fn host_bypassed(host: &str, overrides: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    for raw in overrides.split(';') {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "<local>" {
            if (!h.contains('.') && !h.contains(':')) || h == "localhost" || h.ends_with(".localhost") {
                return true;
            }
            continue;
        }
        if wildcard_match(&pat, &h) {
            return true;
        }
    }
    false
}

fn wildcard_match(pat: &str, text: &str) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star: Option<usize> = None;
    let mut match_ti = 0usize;
    let (pb, tb) = (pat.as_bytes(), text.as_bytes());
    while ti < tb.len() {
        if pi < pb.len() && (pb[pi] == tb[ti] || pb[pi] == b'?') {
            pi += 1;
            ti += 1;
        } else if pi < pb.len() && pb[pi] == b'*' {
            star = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < pb.len() && pb[pi] == b'*' {
        pi += 1;
    }
    pi == pb.len()
}

/// Parses Windows' `ProxyServer` registry value for the given target URL scheme (`http` or `https`).
/// Supports both `host:port` (e.g. Clash Verge `127.0.0.1:7897`) and `http=h:p;https=h:p;socks=h:p`.
pub fn parse_windows_proxy_server(proxy_server: &str, target_scheme: &str) -> Option<String> {
    let raw = proxy_server.trim();
    if raw.is_empty() {
        return None;
    }
    if !raw.contains('=') {
        let s = if raw.contains("://") { raw.to_string() } else { format!("http://{raw}") };
        return Some(s);
    }
    let mut http = None;
    let mut https = None;
    let mut socks = None;
    for part in raw.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else { continue };
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "http" => http = Some(if val.contains("://") { val.to_string() } else { format!("http://{val}") }),
            "https" => https = Some(if val.contains("://") { val.to_string() } else { format!("http://{val}") }),
            "socks" => socks = Some(if val.contains("://") { val.to_string() } else { format!("socks5h://{val}") }),
            _ => {}
        }
    }
    if target_scheme.eq_ignore_ascii_case("https") {
        https.or(http).or(socks)
    } else {
        http.or(https).or(socks)
    }
}

#[cfg(windows)]
fn read_windows_system_proxy() -> Option<(String, String)> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(hkey: isize, subkey: *const u16, options: u32, sam: u32, out: *mut isize) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            name: *const u16,
            reserved: *mut u32,
            val_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }
    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const KEY_READ: u32 = 0x20019;
    const REG_DWORD: u32 = 4;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const MAX_REG_STR_BYTES: u32 = 64 * 1024;
    let to_wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut hkey: isize = 0;
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }
    let read_dword = |name: &str| -> Option<u32> {
        let w = to_wide(name);
        let mut ty: u32 = 0;
        let mut val: u32 = 0;
        let mut len: u32 = std::mem::size_of::<u32>() as u32;
        let rc = unsafe { RegQueryValueExW(hkey, w.as_ptr(), std::ptr::null_mut(), &mut ty, &mut val as *mut u32 as *mut u8, &mut len) };
        (rc == 0 && ty == REG_DWORD).then_some(val)
    };
    let read_sz = |name: &str| -> Option<String> {
        let w = to_wide(name);
        let mut ty: u32 = 0;
        let mut len: u32 = 0;
        let rc = unsafe { RegQueryValueExW(hkey, w.as_ptr(), std::ptr::null_mut(), &mut ty, std::ptr::null_mut(), &mut len) };
        if rc != 0 || !matches!(ty, REG_SZ | REG_EXPAND_SZ) || len == 0 || len > MAX_REG_STR_BYTES {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let rc = unsafe { RegQueryValueExW(hkey, w.as_ptr(), std::ptr::null_mut(), &mut ty, buf.as_mut_ptr(), &mut len) };
        if rc != 0 || len > buf.len() as u32 {
            return None;
        }
        let u16s: Vec<u16> = buf[..len as usize].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let trimmed = u16s.split(|&c| c == 0).next().unwrap_or(&[]);
        Some(String::from_utf16_lossy(trimmed))
    };
    let enabled = read_dword("ProxyEnable").unwrap_or(0) != 0;
    let out = if enabled {
        read_sz("ProxyServer").filter(|s| !s.trim().is_empty()).map(|server| {
            let bypass = read_sz("ProxyOverride").unwrap_or_default();
            (server, bypass)
        })
    } else {
        None
    };
    unsafe {
        RegCloseKey(hkey);
    }
    out
}

#[cfg(not(windows))]
fn read_windows_system_proxy() -> Option<(String, String)> {
    None
}

#[cfg(windows)]
fn cached_windows_system_proxy() -> Option<(String, String)> {
    const TTL: Duration = Duration::from_secs(3);
    static CACHE: LazyLock<Mutex<Option<(Instant, Option<(String, String)>)>>> = LazyLock::new(|| Mutex::new(None));
    {
        let g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, ref val)) = *g
            && at.elapsed() < TTL
        {
            return val.clone();
        }
    }
    let fresh = read_windows_system_proxy();
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), fresh.clone()));
    fresh
}

#[cfg(not(windows))]
fn cached_windows_system_proxy() -> Option<(String, String)> {
    None
}

/// Returns whether a proxy URL resolves target DNS remotely at the proxy (so the client should not issue a local DNS lookup).
/// `http://`, `https://`, `socks5://` (upgraded to `socks5h://`), `socks5h://`, and `socks4a://` all resolve remotely.
pub(crate) fn proxy_url_resolves_remotely(raw_url: &str) -> bool {
    match raw_url.split_once("://") {
        Some((scheme, _)) => !scheme.eq_ignore_ascii_case("socks4"),
        None => true,
    }
}

/// Builds a `ureq::Proxy`, upgrading `socks5://` to `socks5h://` so DNS resolves remotely at the proxy
/// instead of leaking locally (in `ureq 3.5`, `socks5://` defaults `resolve_target = true`).
pub(crate) fn make_ureq_proxy(raw_url: &str) -> Result<ureq::Proxy, String> {
    let rewritten = match raw_url.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("socks5") => format!("socks5h://{rest}"),
        _ => raw_url.to_string(),
    };
    ureq::Proxy::new(&rewritten).map_err(|e| format!("invalid proxy: {e}"))
}

/// Resolves the effective `ureq::Proxy` for `target_url` under `cfg`, plus a display label for diagnostics/Test.
pub fn resolve_effective_proxy(cfg: &ProxyConfig, target_url: &str) -> Result<Option<(ureq::Proxy, String)>, String> {
    match cfg.mode {
        ProxyMode::Direct => Ok(None),
        ProxyMode::Manual => {
            let host = crate::net::url_origin(target_url).map(|(_, h, _)| h).unwrap_or_default();
            if !cfg.bypass.trim().is_empty() && host_bypassed(&host, &cfg.bypass) {
                return Ok(None);
            }
            let full = build_proxy_url(&cfg.url, cfg.username.as_deref(), cfg.password.as_deref())?;
            let display = redact_proxy_url(&build_proxy_url(&cfg.url, None, None).unwrap_or_else(|_| cfg.url.clone()));
            let p = make_ureq_proxy(&full)?;
            Ok(Some((p, display)))
        }
        ProxyMode::System => {
            let scheme = target_url.split_once("://").map_or("https", |(s, _)| s);
            let host = crate::net::url_origin(target_url).map(|(_, h, _)| h).unwrap_or_default();
            if let Some((server, bypass)) = cached_windows_system_proxy() {
                if !host_bypassed(&host, &bypass)
                    && let Some(p_url) = parse_windows_proxy_server(&server, scheme)
                {
                    let redacted = redact_proxy_url(&p_url);
                    let p = make_ureq_proxy(&p_url).map_err(|e| format!("invalid system proxy '{redacted}': {e}"))?;
                    return Ok(Some((p, redacted)));
                }
                return Ok(None);
            }
            if let Some(env_proxy) = ureq::Proxy::try_from_env() {
                if let Ok(uri) = target_url.parse::<ureq::http::Uri>()
                    && env_proxy.is_no_proxy(&uri)
                {
                    return Ok(None);
                }
                return Ok(Some((env_proxy, "environment proxy".into())));
            }
            Ok(None)
        }
    }
}

/// Builds a `ureq::Agent` configured with `proxy_opt` (manual redirect disabled; SSRF/cookie checks run in `net::get`).
/// For direct connections (no proxy, non-test builds), attaches [`crate::net::SsrfResolver`] to prevent DNS rebinding TOCTOU.
pub(crate) fn build_agent(read_timeout: Duration, proxy_opt: Option<ureq::Proxy>) -> ureq::Agent {
    let is_proxied = proxy_opt.is_some();
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(read_timeout))
        .timeout_recv_body(None)
        .timeout_per_read(Some(read_timeout))
        .max_redirects(0)
        .proxy(proxy_opt)
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build())
        .build();
    #[cfg(not(feature = "test-loopback"))]
    if !is_proxied {
        return ureq::Agent::with_parts(config, ureq::unversioned::transport::DefaultConnector::default(), crate::net::SsrfResolver);
    }
    let _ = is_proxied;
    ureq::Agent::new_with_config(config)
}

/// Tests `cfg` by sending a lightweight request to `test_url` (defaults to `https://example.com`).
/// Returns `(http_status, elapsed_ms, effective_proxy_label)`.
pub fn test_proxy(cfg: &ProxyConfig, test_url: &str) -> Result<(u16, u64, String), String> {
    let target = if test_url.trim().is_empty() { "https://example.com" } else { test_url.trim() };
    if crate::net::is_blocked_url(target) {
        return Err("test URL cannot be a local/loopback address".into());
    }
    #[cfg(not(feature = "test-loopback"))]
    if crate::net::is_blocked_url_resolved(target) {
        return Err("test URL resolves to a local/loopback address".into());
    }
    let resolved = resolve_effective_proxy(cfg, target)?;
    let (proxy_obj, label) = match resolved {
        Some((p, l)) => (Some(p), redact_proxy_url(&l)),
        None => (None, "direct".into()),
    };
    let agent = build_agent(Duration::from_secs(10), proxy_obj);
    let started = Instant::now();
    let mut resp = agent.head(target).call().map_err(|e| e.to_string())?;
    let mut status = resp.status().as_u16();
    // Fall back to a 1-byte ranged GET when a server rejects HEAD (405 Method Not Allowed / 501 Not Implemented).
    if matches!(status, 405 | 501) {
        resp = agent.get(target).header("Range", "bytes=0-0").call().map_err(|e| e.to_string())?;
        status = resp.status().as_u16();
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    Ok((status, elapsed_ms, label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_per_scheme_windows_proxy_server() {
        assert_eq!(parse_windows_proxy_server("127.0.0.1:7897", "https").as_deref(), Some("http://127.0.0.1:7897"));
        assert_eq!(parse_windows_proxy_server("http=127.0.0.1:7890;socks=127.0.0.1:7891", "https").as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(parse_windows_proxy_server("socks=127.0.0.1:7891", "https").as_deref(), Some("socks5h://127.0.0.1:7891"));
        assert_eq!(parse_windows_proxy_server("", "https"), None);
    }

    #[test]
    fn socks5_upgrades_to_remote_dns_and_manual_bypass_skips_proxy() {
        let p = make_ureq_proxy("socks5://127.0.0.1:7897").unwrap();
        assert!(!p.resolve_target(), "socks5 must resolve DNS remotely to avoid DNS leaks");
        let cfg = ProxyConfig {
            mode: ProxyMode::Manual,
            url: "socks5://127.0.0.1:7897".into(),
            username: None,
            password: None,
            bypass: "localhost;192.168.*;*.local".into(),
        };
        assert!(resolve_effective_proxy(&cfg, "http://192.168.1.50/file.bin").unwrap().is_none());
        assert!(resolve_effective_proxy(&cfg, "https://example.com/file.bin").unwrap().is_some());
    }

    #[test]
    fn build_proxy_url_preserves_at_in_path() {
        let u = build_proxy_url("http://127.0.0.1:7897/a@b", Some("u"), Some("p")).unwrap();
        assert_eq!(u, "http://u:p@127.0.0.1:7897/a@b");
    }

    #[test]
    fn respects_windows_proxy_override_wildcards_and_local() {
        let ov = "localhost;127.*;*.internal.corp;<local>";
        assert!(host_bypassed("localhost", ov));
        assert!(host_bypassed("127.0.0.1", ov));
        assert!(host_bypassed("api.internal.corp", ov));
        assert!(host_bypassed("intranet", ov));
        assert!(!host_bypassed("github.com", ov));
    }

    #[test]
    fn builds_manual_proxy_url_with_encoded_auth() {
        assert_eq!(build_proxy_url("127.0.0.1:7897", None, None).unwrap(), "http://127.0.0.1:7897");
        assert_eq!(build_proxy_url("socks5://127.0.0.1:1080", Some("a@b"), Some("p:w")).unwrap(), "socks5://a%40b:p%3Aw@127.0.0.1:1080");
        assert!(build_proxy_url("ftp://127.0.0.1:21", None, None).is_err());
        assert!(build_proxy_url("", None, None).is_err());
    }
}
