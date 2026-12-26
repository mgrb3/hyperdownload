//! The requests: a first look at the file (its size, whether the server answers byte ranges, its name) and the fetch of one range.

use std::io::Read;
use std::time::Duration;

use crate::Request;

// Bound read-ahead on each socket. Only the bytes actually returned are charged.
pub(crate) fn read_size(room: usize, global: &crate::Limit, job: &crate::Limit) -> usize {
    [global.rate(), job.rate()]
        .into_iter()
        .filter(|&r| r != 0)
        .fold(room, |n, rate| n.min((rate as usize / 20).max(1)))
}

pub(crate) fn agent() -> ureq::Agent {
    agent_with_read_timeout(Duration::from_secs(30))
}

pub(crate) fn agent_with_read_timeout(read_timeout: Duration) -> ureq::Agent {
    crate::proxy::build_agent(read_timeout, None)
}

/// Returns `(agent, check_local_dns)` configured for the effective proxy of `url` (respecting System/Manual/Direct modes).
/// `check_local_dns` is `true` only for local-DNS proxies (`socks4://`): direct connections use `SsrfResolver`, and
/// remote-DNS proxies (`http://`, `https://`, `socks5h://`, `socks4a://`) skip local DNS to prevent DNS leaks.
fn agent_for_url(fallback: &ureq::Agent, url: &str) -> Result<(ureq::Agent, bool), Fail> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    static CACHE: LazyLock<Mutex<(u64, HashMap<String, ureq::Agent>)>> =
        LazyLock::new(|| Mutex::new((u64::MAX, HashMap::new())));

    let cfg = crate::proxy::proxy();
    let epoch = crate::proxy::proxy_gen();
    let resolved = crate::proxy::resolve_effective_proxy(&cfg, url).map_err(|e| Fail::Again(format!("proxy error: {e}"), None))?;
    let Some((proxy_obj, key)) = resolved else {
        // Direct connection: reuse caller's unproxied agent (with SsrfResolver attached).
        return Ok((fallback.clone(), false));
    };
    let check_local_dns = !crate::proxy::proxy_url_resolves_remotely(&key);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.0 != epoch {
        cache.0 = epoch;
        cache.1.clear();
    }
    if let Some(a) = cache.1.get(&key) {
        return Ok((a.clone(), check_local_dns));
    }
    let a = crate::proxy::build_agent(Duration::from_secs(30), Some(proxy_obj));
    if cache.1.len() >= 8 {
        cache.1.clear();
    }
    cache.1.insert(key, a.clone());
    Ok((a, check_local_dns))
}

/// What the first answer told.
// (no Debug: the body has none)
pub(crate) struct Probe {
    /// The address after the redirects.
    pub url: String,
    pub total: Option<u64>,
    pub ranges: bool,
    pub name: Option<String>,
    pub validator: Option<String>,
    /// The body of that first answer when the server does not do ranges, or a reusable 206 `bytes=0-` stream when total is known.
    pub body: Option<ureq::BodyReader<'static>>,
}

/// Blocks loopback, unspecified/`0.0.0.0/8`, link-local/cloud-metadata, multicast, broadcast,
/// IPv4-mapped/compatible IPv6, and NAT64 well-known prefix addresses.
/// Intentionally keeps RFC1918 private LAN ranges allowed so home NAS/router downloads keep working.
pub fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.octets()[0] == 0
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let nat64_v4 = (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0]).then(|| {
                let b = v6.octets();
                std::net::Ipv4Addr::new(b[12], b[13], b[14], b[15])
            });
            let v4_translated = (seg[0..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0).then(|| {
                let b = v6.octets();
                std::net::Ipv4Addr::new(b[12], b[13], b[14], b[15])
            });
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| is_blocked_ip(IpAddr::V4(v4)))
                || v6.to_ipv4().is_some_and(|v4| is_blocked_ip(IpAddr::V4(v4)))
                || nat64_v4.is_some_and(|v4| is_blocked_ip(IpAddr::V4(v4)))
                || v4_translated.is_some_and(|v4| is_blocked_ip(IpAddr::V4(v4)))
        }
    }
}

/// Custom `ureq` resolver for direct (unproxied) connections that rejects loopback, link-local,
/// metadata, and other blocked IPs at socket-resolution time, closing DNS-rebinding TOCTOU gaps.
#[cfg(not(feature = "test-loopback"))]
#[derive(Debug, Default)]
pub(crate) struct SsrfResolver;

#[cfg(not(feature = "test-loopback"))]
impl ureq::unversioned::resolver::Resolver for SsrfResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addrs = ureq::unversioned::resolver::DefaultResolver::default().resolve(uri, config, timeout)?;
        if addrs.iter().any(|addr| is_blocked_ip(addr.ip())) {
            return Err(ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "local, loopback, or metadata URLs are not allowed",
            )));
        }
        Ok(addrs)
    }
}

/// Parses shorthand IPv4 notations such as `2130706433`, `0x7f000001`, `127.1`, or `0177.0.0.1`.
fn parse_ipv4_shorthand(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut vals = Vec::with_capacity(parts.len());
    for p in &parts {
        if p.is_empty() {
            return None;
        }
        let v = if let Some(hex) = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16).ok()?
        } else if p.starts_with('0') && p.len() > 1 && p.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            u64::from_str_radix(&p[1..], 8).ok()?
        } else if p.bytes().all(|b| b.is_ascii_digit()) {
            p.parse::<u64>().ok()?
        } else {
            return None;
        };
        vals.push(v);
    }
    let ip: u32 = match vals.as_slice() {
        [a] if *a <= u32::MAX as u64 => *a as u32,
        [a, b] if *a <= 0xff && *b <= 0x00ff_ffff => ((*a as u32) << 24) | (*b as u32),
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => ((*a as u32) << 24) | ((*b as u32) << 16) | (*c as u32),
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => {
            ((*a as u32) << 24) | ((*b as u32) << 16) | ((*c as u32) << 8) | (*d as u32)
        }
        _ => return None,
    };
    Some(std::net::Ipv4Addr::from(ip))
}

fn split_url_host_port(u: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = u.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
        let (h, after) = inner.split_once(']')?;
        if h.contains('%') {
            return None;
        }
        let p = after.strip_prefix(':').and_then(|s| s.parse::<u16>().ok()).unwrap_or(default_port);
        (h, p)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, p.parse::<u16>().ok()?),
            _ => (hostport, default_port),
        }
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    Some((scheme, lower, port))
}

/// Checks a URL string for disallowed schemes, `localhost`, loopback, unspecified, and link-local/metadata IPs
/// (including non-canonical decimal/hex/octal IPv4 forms and IPv4-mapped IPv6).
pub fn is_blocked_url(u: &str) -> bool {
    let Some((_, host, _)) = split_url_host_port(u) else { return true };
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "metadata.google.internal"
        || [".nip.io", ".sslip.io", ".xip.io", ".localtest.me", ".lvh.me"]
            .iter()
            .any(|sfx| host.ends_with(sfx) || host == &sfx[1..])
    {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return is_blocked_ip(ip);
    }
    if let Some(v4) = parse_ipv4_shorthand(&host) {
        return is_blocked_ip(std::net::IpAddr::V4(v4));
    }
    false
}

/// Runs [`is_blocked_url`] and also resolves DNS, blocking hosts that resolve to loopback, unspecified, or link-local IPs.
pub fn is_blocked_url_resolved(u: &str) -> bool {
    use std::net::ToSocketAddrs;
    if is_blocked_url(u) {
        return true;
    }
    let Some((_, host, port)) = split_url_host_port(u) else { return true };
    if host.parse::<std::net::IpAddr>().is_ok() || parse_ipv4_shorthand(&host).is_some() {
        return false;
    }
    if let Ok(addrs) = (host.as_str(), port).to_socket_addrs() {
        for addr in addrs {
            if is_blocked_ip(addr.ip()) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn url_origin(u: &str) -> Option<(String, String, u16)> {
    split_url_host_port(u)
}

/// Strips cookies on cross-origin requests and `Referer` on HTTPS→HTTP downgrades.
pub(crate) fn for_url(req: &Request, url: &str) -> Request {
    let auth_url = req.original_url.as_deref().filter(|u| !u.is_empty()).unwrap_or(&req.url);
    let req_origin = url_origin(auth_url);
    let dst_origin = url_origin(url);
    let same = dst_origin.is_some() && dst_origin == req_origin;
    let ref_origin = req.referer.as_deref().and_then(url_origin);
    let same_ref = dst_origin.is_some() && ref_origin == dst_origin;
    let ref_downgrade = req.referer.as_deref().is_some_and(|r| r.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")))
        && dst_origin.as_ref().is_some_and(|(s, _, _)| s == "http");
    let referer = if ref_downgrade {
        None
    } else if !same_ref {
        ref_origin.map(|(s, h, p)| {
            let def = if s == "https" { 443 } else { 80 };
            if p == def { format!("{s}://{h}/") } else { format!("{s}://{h}:{p}/") }
        })
    } else {
        req.referer.clone()
    };
    Request {
        url: url.to_string(),
        cookie: if same { req.cookie.clone() } else { None },
        referer,
        ..req.clone()
    }
}

/// Resolves an HTTP `Location` header relative to `base`.
pub(crate) fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    let loc = location.trim();
    if loc.is_empty() || loc.chars().any(|c| c.is_control()) {
        return None;
    }
    let lower = loc.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(loc.to_string());
    }
    if loc.contains("://") {
        return None;
    }
    let (scheme, rest) = base.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if let Some(after) = loc.strip_prefix("//") {
        return Some(format!("{scheme}://{after}"));
    }
    if loc.starts_with('/') {
        return Some(format!("{scheme}://{authority}{loc}"));
    }
    if loc.starts_with('?') {
        let no_frag = base.split('#').next().unwrap_or(base);
        let no_query = no_frag.split('?').next().unwrap_or(no_frag);
        return Some(format!("{no_query}{loc}"));
    }
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let path = no_query.split_once('/').map_or("", |(_, p)| p);
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    if dir.is_empty() {
        Some(format!("{scheme}://{authority}/{loc}"))
    } else {
        Some(format!("{scheme}://{authority}/{dir}/{loc}"))
    }
}

/// An answer that is not a success.
#[derive(Debug)]
pub(crate) enum Fail {
    /// The server said no (4xx other than 408/416/429): asking again will not help.
    Refused(u16),
    /// A URL or redirect target was rejected by SSRF policy.
    Blocked(String),
    /// The server answered 200 for a ranged request with `If-Range`: the file changed on the server.
    Changed,
    /// The requested range is not satisfiable (HTTP 416): re-probe to reconcile the file state.
    RangeMismatch,
    /// Anything that may pass (408, 429, 5xx, a lost connection, a timeout), with an optional `Retry-After` wait.
    Again(String, Option<Duration>),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Refused(code) => write!(f, "the server refused the download (HTTP {code})"),
            Fail::Blocked(msg) => f.write_str(msg),
            Fail::Changed => f.write_str("the file changed on the server"),
            Fail::RangeMismatch => f.write_str("the requested byte range was not satisfiable (HTTP 416)"),
            Fail::Again(e, _) => f.write_str(e),
        }
    }
}

/// Whether an HTTP status code is transient and worth retrying automatically.
pub(crate) fn is_transient_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..600).contains(&status)
}

/// Parses a `Retry-After` header (integer seconds or RFC 9110 HTTP-date), clamped to 1..=60 s.
pub(crate) fn retry_after_str(raw: &str, now_unix: i64) -> Option<Duration> {
    let s = raw.trim();
    if let Ok(secs) = s.parse::<u64>() {
        return Some(Duration::from_secs(secs.clamp(1, 60)));
    }
    let target = parse_http_date_unix(s)?;
    let delta = target.saturating_sub(now_unix);
    if delta <= 0 {
        return Some(Duration::from_secs(1));
    }
    Some(Duration::from_secs((delta as u64).clamp(1, 60)))
}

/// Parses an IMF-fixdate HTTP-date (`Wed, 21 Oct 2026 07:28:00 GMT`) into Unix epoch seconds.
fn parse_http_date_unix(s: &str) -> Option<i64> {
    let rest = s.split_once(',').map_or(s, |(_, r)| r).trim();
    let mut parts = rest.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let mon_s = parts.next()?;
    let year: i64 = parts.next()?.parse().ok()?;
    let time_s = parts.next()?;
    let _tz = parts.next()?;
    let month: i64 = match mon_s.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let mut tp = time_s.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let min: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) || year < 1970 {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

pub(crate) fn retry_after(resp: &ureq::http::Response<ureq::Body>) -> Option<Duration> {
    let raw = header(resp, "retry-after")?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    retry_after_str(&raw, now)
}

const MAX_REDIRECTS: usize = 10;

fn get_once(agent: &ureq::Agent, url: &str, req: &Request, range: Option<(u64, Option<u64>)>, validator: Option<&str>) -> Result<ureq::http::Response<ureq::Body>, Fail> {
    let mut r = agent.get(url);
    if let Some((from, to)) = range {
        let to = to.map(|t| t.to_string()).unwrap_or_default();
        r = r.header("Range", format!("bytes={from}-{to}"));
    }
    if let Some(v) = validator {
        r = r.header("If-Range", v);
    }
    if let Some(v) = &req.referer {
        r = r.header("Referer", v);
    }
    if let Some(v) = &req.cookie {
        r = r.header("Cookie", v);
    }
    if let Some(v) = &req.user_agent {
        r = r.header("User-Agent", v);
    }
    r.call().map_err(|e| match &e {
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            Fail::Blocked(io.to_string())
        }
        _ => Fail::Again(e.to_string(), None),
    })
}

/// Sends a GET request while manually following up to [`MAX_REDIRECTS`] redirects, re-applying
/// [`for_url`] (stripping cross-origin `Cookie` and HTTPS→HTTP `Referer`) and SSRF checks on every hop.
fn get(agent: &ureq::Agent, url: &str, req: &Request, range: Option<(u64, Option<u64>)>, validator: Option<&str>) -> Result<(String, ureq::http::Response<ureq::Body>), Fail> {
    let mut cur = url.to_string();
    for hop in 0..=MAX_REDIRECTS {
        #[cfg(not(feature = "test-loopback"))]
        if is_blocked_url(&cur) {
            return Err(Fail::Blocked("local, loopback, or metadata URLs are not allowed".into()));
        }
        let scoped = for_url(req, &cur);
        let (hop_agent, check_local_dns) = agent_for_url(agent, &cur)?;
        #[cfg(not(feature = "test-loopback"))]
        if check_local_dns && is_blocked_url_resolved(&cur) {
            return Err(Fail::Blocked("URL resolves to a local, loopback, or metadata address".into()));
        }
        let _ = check_local_dns;
        let resp = get_once(&hop_agent, &cur, &scoped, range, validator)?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(Fail::Again("too many redirects".into(), None));
            }
            let Some(loc) = header(&resp, "location") else {
                return Err(Fail::Again(format!("HTTP {status} redirect without Location header"), None));
            };
            let Some(next) = resolve_redirect(&cur, &loc) else {
                return Err(Fail::Blocked("redirect target is invalid or uses a disallowed scheme".into()));
            };
            cur = next;
            continue;
        }
        return Ok((cur, resp));
    }
    Err(Fail::Again("too many redirects".into(), None))
}

/// A header's value. Bytes beyond ASCII are read as UTF-8 when they are that, else as Latin-1: servers do send a name like
/// `filename="büyük.zip"` raw, which `to_str` refuses.
fn header(resp: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    let bytes = resp.headers().get(name)?.as_bytes();
    Some(match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    })
}

/// `bytes 0-0/12345` → 12345 (`*` for an unknown size → None).
pub(crate) fn total_of_content_range(v: &str) -> Option<u64> {
    v.rsplit('/').next()?.trim().parse().ok()
}

/// RFC 9110 §13.1.5: If-Range accepts only a strong quoted entity-tag ("...") or an HTTP-date.
/// Some servers (e.g. Dropbox) send an unquoted ETag; sending it in If-Range causes 403.
fn strong_validator(resp: &ureq::http::Response<ureq::Body>) -> Option<String> {
    header(resp, "etag")
        .filter(|e| e.starts_with('"') && e.ends_with('"') && e.len() >= 2)
        .or_else(|| header(resp, "last-modified"))
}

/// Performs a lightweight metadata probe (`HEAD`, falling back to a 1-byte `Range: bytes=0-0` GET on HTTP 403/405/501
/// or when `HEAD` omits `Content-Disposition`) with SSRF and proxy-per-hop checks to resolve real filename and size.
pub(crate) fn probe_meta(agent: &ureq::Agent, req: &Request) -> Option<(String, Option<String>, Option<u64>)> {
    fn send_method(
        agent: &ureq::Agent,
        url: &str,
        req: &Request,
        is_head: bool,
    ) -> Result<(String, ureq::http::Response<ureq::Body>), Fail> {
        let mut cur = url.to_string();
        for hop in 0..=MAX_REDIRECTS {
            #[cfg(not(feature = "test-loopback"))]
            if is_blocked_url(&cur) {
                return Err(Fail::Blocked("local, loopback, or metadata URLs are not allowed".into()));
            }
            let scoped = for_url(req, &cur);
            let (hop_agent, check_local_dns) = agent_for_url(agent, &cur)?;
            #[cfg(not(feature = "test-loopback"))]
            if check_local_dns && is_blocked_url_resolved(&cur) {
                return Err(Fail::Blocked("URL resolves to a local, loopback, or metadata address".into()));
            }
            let _ = check_local_dns;
            let resp = if is_head {
                let mut r = hop_agent.head(&cur);
                if let Some(v) = &scoped.referer {
                    r = r.header("Referer", v);
                }
                if let Some(v) = &scoped.cookie {
                    r = r.header("Cookie", v);
                }
                if let Some(v) = &scoped.user_agent {
                    r = r.header("User-Agent", v);
                }
                r.call().map_err(|e| Fail::Again(e.to_string(), None))?
            } else {
                get_once(&hop_agent, &cur, &scoped, Some((0, Some(0))), None)?
            };
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return Err(Fail::Again("too many redirects".into(), None));
                }
                let Some(loc) = header(&resp, "location") else {
                    return Err(Fail::Again("redirect without Location".into(), None));
                };
                let Some(next) = resolve_redirect(&cur, &loc) else {
                    return Err(Fail::Blocked("invalid redirect".into()));
                };
                cur = next;
                continue;
            }
            return Ok((cur, resp));
        }
        Err(Fail::Again("too many redirects".into(), None))
    }

    let parse_resp = |url: String, resp: &ureq::http::Response<ureq::Body>| -> Option<(String, Option<String>, Option<u64>)> {
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return None;
        }
        let disp_name = header(resp, "content-disposition").and_then(|d| crate::names::from_disposition(&d));
        let url_name = crate::names::from_url(&url);
        let name = disp_name.or(url_name);
        let total = if status == 206 {
            header(resp, "content-range").and_then(|v| total_of_content_range(&v))
        } else {
            header(resp, "content-length").and_then(|v| v.trim().parse().ok())
        };
        Some((url, name, total))
    };

    match send_method(agent, &req.url, req, true) {
        Ok((u, r)) => {
            let st = r.status().as_u16();
            let has_disp = header(&r, "content-disposition").is_some();
            if matches!(st, 403 | 405 | 501) || ((200..300).contains(&st) && !has_disp) {
                if let Ok((u2, r2)) = send_method(agent, &req.url, req, false)
                    && let Some(parsed) = parse_resp(u2, &r2)
                {
                    return Some(parsed);
                }
            }
            parse_resp(u, &r)
        }
        Err(Fail::Again(_, _)) => {
            let (u2, r2) = send_method(agent, &req.url, req, false).ok()?;
            parse_resp(u2, &r2)
        }
        Err(_) => None,
    }
}

pub(crate) fn probe(agent: &ureq::Agent, req: &Request) -> Result<Probe, Fail> {
    let (url, resp) = get(agent, &req.url, req, Some((0, None)), None)?;
    let status = resp.status().as_u16();
    // HTTP 416 on `Range: bytes=0-` commonly happens for 0-byte files: retry once without Range.
    let (url, resp, status) = if status == 416 {
        if let Some(cr) = header(&resp, "content-range")
            && cr.trim().eq_ignore_ascii_case("bytes */0")
        {
            let name = header(&resp, "content-disposition").and_then(|d| crate::names::from_disposition(&d)).or_else(|| crate::names::from_url(&url));
            let validator = strong_validator(&resp);
            return Ok(Probe { url, total: Some(0), ranges: false, name, validator, body: None });
        }
        let (u2, r2) = get(agent, &req.url, req, None, None)?;
        let s2 = r2.status().as_u16();
        (u2, r2, s2)
    } else {
        (url, resp, status)
    };
    if is_transient_status(status) {
        return Err(Fail::Again(format!("HTTP {status}"), retry_after(&resp)));
    }
    if (400..500).contains(&status) {
        return Err(Fail::Refused(status));
    }
    if !(200..300).contains(&status) {
        return Err(Fail::Again(format!("HTTP {status}"), retry_after(&resp)));
    }
    let name = header(&resp, "content-disposition").and_then(|d| crate::names::from_disposition(&d)).or_else(|| crate::names::from_url(&url));
    let validator = strong_validator(&resp);
    if status == 206 {
        let cr = header(&resp, "content-range");
        let total = cr.as_deref().and_then(total_of_content_range);
        let starts_at_zero = cr.as_deref().is_some_and(|v| v.starts_with("bytes 0-"));
        // Keep the initial 206 stream when it starts at 0 and total is known (avoids duplicate request and fixes Dropbox 403).
        let body = if starts_at_zero && total.is_some() { Some(resp.into_body().into_reader()) } else { None };
        return Ok(Probe { url, total, ranges: total.is_some(), name, validator, body });
    }
    let total = header(&resp, "content-length").and_then(|v| v.trim().parse().ok());
    Ok(Probe { url, total, ranges: false, name, validator, body: Some(resp.into_body().into_reader()) })
}

/// The body for `[from, to)` of the file. `Err` when the server does not answer that range as asked (it changed, or no ranges now).
pub(crate) fn fetch(agent: &ureq::Agent, url: &str, req: &Request, from: u64, to: u64, validator: Option<&str>) -> Result<impl Read + use<>, Fail> {
    let (_final_url, resp) = get(agent, url, req, Some((from, Some(to.saturating_sub(1)))), validator)?;
    let status = resp.status().as_u16();
    if status == 416 {
        return Err(Fail::RangeMismatch);
    }
    if is_transient_status(status) {
        return Err(Fail::Again(format!("HTTP {status}"), retry_after(&resp)));
    }
    if (400..500).contains(&status) {
        return Err(Fail::Refused(status));
    }
    if status == 200 && validator.is_some() {
        return Err(Fail::Changed);
    }
    if status != 206 {
        return Err(Fail::Again(format!("the server did not answer the range (HTTP {status})"), retry_after(&resp)));
    }
    let starts = header(&resp, "content-range").and_then(|v| {
        let rest = v.get(..6).filter(|p| p.eq_ignore_ascii_case("bytes ")).map(|_| &v[6..])?;
        rest.trim_start().split('-').next()?.trim().parse::<u64>().ok()
    });
    if starts != Some(from) {
        return Err(Fail::Again("the server answered another range".into(), None));
    }
    Ok(resp.into_body().into_reader())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_size_from_a_content_range() {
        assert_eq!(super::total_of_content_range("bytes 0-0/12345"), Some(12345));
        assert_eq!(super::total_of_content_range("bytes 0-99/*"), None);
    }

    #[test]
    fn retry_after_parses_seconds_and_http_date() {
        use std::time::Duration;
        assert_eq!(super::retry_after_str("12", 100), Some(Duration::from_secs(12)));
        assert_eq!(super::retry_after_str("120", 100), Some(Duration::from_secs(60)));
        assert_eq!(super::retry_after_str("Thu, 01 Jan 1970 00:00:25 GMT", 10), Some(Duration::from_secs(15)));
        assert_eq!(super::retry_after_str("Thu, 01 Jan 1970 00:00:05 GMT", 10), Some(Duration::from_secs(1)));
    }

    #[test]
    fn transient_http_statuses_are_retried() {
        assert!(super::is_transient_status(408));
        assert!(super::is_transient_status(429));
        assert!(super::is_transient_status(500));
        assert!(super::is_transient_status(503));
        assert!(!super::is_transient_status(403));
        assert!(!super::is_transient_status(404));
        assert!(!super::is_transient_status(410));
    }

    #[test]
    #[cfg(feature = "test-loopback")]
    fn slow_steady_body_outlives_per_read_timeout_while_stall_times_out() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let slow = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_port = slow.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = slow.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n");
                for b in b"abcdef" {
                    std::thread::sleep(Duration::from_millis(150));
                    if s.write_all(&[*b]).is_err() {
                        break;
                    }
                    let _ = s.flush();
                }
            }
        });

        let agent = super::agent_with_read_timeout(Duration::from_millis(350));
        let mut resp = agent.get(&format!("http://127.0.0.1:{slow_port}/slow")).call().unwrap();
        let mut out = String::new();
        resp.body_mut().as_reader().read_to_string(&mut out).expect("steady slow transfer must not time out");
        assert_eq!(out, "abcdef");

        let stall = TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_port = stall.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = stall.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n");
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(900));
            }
        });

        let mut resp = agent.get(&format!("http://127.0.0.1:{stall_port}/stall")).call().unwrap();
        let mut buf = [0u8; 16];
        let err = resp.body_mut().as_reader().read(&mut buf).expect_err("stalled body must time out");
        assert!(err.kind() == std::io::ErrorKind::TimedOut || err.to_string().to_lowercase().contains("timeout"), "unexpected error: {err:?}");
    }

    #[test]
    fn blocks_loopback_link_local_and_shorthand_ips_while_allowing_lan() {
        assert!(super::is_blocked_url("http://127.0.0.1:8080/a"));
        assert!(super::is_blocked_url("http://2130706433/a"));
        assert!(super::is_blocked_url("http://0x7f000001/a"));
        assert!(super::is_blocked_url("http://127.1/a"));
        assert!(super::is_blocked_url("http://0177.0.0.1/a"));
        assert!(super::is_blocked_url("http://localhost/a"));
        assert!(super::is_blocked_url("http://sub.localhost/a"));
        assert!(super::is_blocked_url("http://[::1]/a"));
        assert!(super::is_blocked_url("http://[::ffff:127.0.0.1]/a"));
        assert!(super::is_blocked_url("http://[fe80::1]/a"));
        assert!(super::is_blocked_url("http://169.254.169.254/latest/meta-data/"));
        assert!(super::is_blocked_url("http://169.254.10.20/x"));
        assert!(super::is_blocked_url("http://0.0.0.0/a"));
        assert!(super::is_blocked_url("http://0.1.2.3/a"));
        assert!(super::is_blocked_url("http://[64:ff9b::127.0.0.1]/a"));
        assert!(super::is_blocked_url("http://[::127.0.0.1]/a"));
        assert!(super::is_blocked_url("file:///C:/Windows/win.ini"));
        assert!(!super::is_blocked_url("https://example.com/file.zip"));
        assert!(!super::is_blocked_url("http://192.168.1.10:8080/backup.tar"));
        assert!(!super::is_blocked_url("http://10.0.0.5/file.bin"));
    }

    #[test]
    fn resolves_relative_and_rejects_bad_redirects() {
        assert_eq!(super::resolve_redirect("https://a.com/dir/file.zip", "https://b.com/x.zip").as_deref(), Some("https://b.com/x.zip"));
        assert_eq!(super::resolve_redirect("https://a.com/dir/file.zip", "//cdn.a.com/x.zip").as_deref(), Some("https://cdn.a.com/x.zip"));
        assert_eq!(super::resolve_redirect("https://a.com/dir/file.zip", "/new/x.zip").as_deref(), Some("https://a.com/new/x.zip"));
        assert_eq!(super::resolve_redirect("https://a.com/dir/file.zip", "other.zip").as_deref(), Some("https://a.com/dir/other.zip"));
        assert_eq!(super::resolve_redirect("https://a.com/dir/file.zip?old=1", "?sig=abc").as_deref(), Some("https://a.com/dir/file.zip?sig=abc"));
        assert_eq!(super::resolve_redirect("https://a.com/file.zip", "file:///etc/passwd"), None);
        assert_eq!(super::resolve_redirect("https://a.com/file.zip", "https://b.com/\r\nX: 1"), None);
    }
}
