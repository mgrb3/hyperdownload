//! The native messaging host: what the browser extension talks to (`hyperdownload.exe --native-host`, started by Chrome or Edge with
//! the extension's origin as its argument). Messages are JSON, each after its length (4 bytes, little-endian), on stdin and stdout.
//!
//!   {"type":"ping"}                          -> {"ok":true,"version":"0.1.0"}
//!   {"type":"add","url":…,"name":…,"referer":…,"cookie":…,"userAgent":…}
//!                                            -> {"ok":true,"gid":"…"} or {"ok":false,"error":"…"}
//!
//! Where the program keeps its data, where downloads go and which rustyfiles shows them come from `host.json` beside the exe,
//! written by rustyfiles when it installs the add-on (`{"data": …, "downloads": …, "rustyfiles": …}`). The running program is found by
//! its `rpc.json` there, and started when it is not running; once a download is added, rustyfiles is asked to show it
//! (`rustyfiles.exe --hd-follow=<gid>`, which a running rustyfiles takes as a message to its window).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub struct Places {
    pub data: PathBuf,
    pub downloads: PathBuf,
    pub rustyfiles: Option<PathBuf>,
    pub ask_folder: bool,
    pub existing_file: String,
    pub recycle_bin_action: String,
    pub notify: bool,
    pub notify_sound: bool,
    pub notify_only_background: bool,
}

pub fn places() -> Places {
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)).unwrap_or_default();
    let v: Value = std::fs::read(exe_dir.join("host.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let path = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from);
    Places {
        data: path("data").unwrap_or_else(crate::hub::default_data_dir),
        downloads: path("downloads").unwrap_or_else(crate::hub::default_downloads),
        rustyfiles: path("rustyfiles").filter(|p| {
            let s = p.to_string_lossy().replace('/', "\\");
            let sl = s.to_ascii_lowercase();
            !sl.starts_with(r"\\")
                && p.is_absolute()
                && !p.components().any(|c| matches!(c, std::path::Component::ParentDir))
                && p.file_name().is_some_and(|n| {
                    let nl = n.to_string_lossy().to_ascii_lowercase();
                    nl == "rustyfiles.exe" || nl == "rustyfiles"
                })
                && p.is_file()
        }),
        ask_folder: v.get("askFolder").and_then(Value::as_bool).unwrap_or(false),
        existing_file: v.get("existingFile").and_then(Value::as_str).unwrap_or("ask").to_string(),
        recycle_bin_action: v.get("recycleBinAction").and_then(Value::as_str).unwrap_or("ask").to_string(),
        notify: v.get("notify").and_then(Value::as_bool).unwrap_or(true),
        notify_sound: v.get("notifySound").and_then(Value::as_bool).unwrap_or(false),
        notify_only_background: v.get("notifyOnlyBackground").and_then(Value::as_bool).unwrap_or(true),
    }
}

/// Whether the program was started as a browser's native messaging host: by Chrome or Edge (the extension's origin as the argument,
/// or `--native-host`), or by Firefox (the path of the host's manifest, then the id of the extension that asked).
pub fn is_native_host(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("--native-host") => true,
        Some(a) if a.starts_with("chrome-extension://") => true,
        Some(a) if a.to_ascii_lowercase().ends_with(".json") => args.get(1).is_some_and(|id| id.contains('@') || id.starts_with('{')),
        _ => false,
    }
}

enum ReadMsg {
    Msg(Value),
    BadJson,
    Eof,
}

fn read_message(input: &mut impl Read) -> ReadMsg {
    let mut len = [0u8; 4];
    if input.read_exact(&mut len).is_err() {
        return ReadMsg::Eof;
    }
    let n = u32::from_le_bytes(len) as usize;
    // (the browser sends at most 4 GB; anything over 1 MB is not one of ours)
    if n > 1 << 20 {
        return ReadMsg::Eof;
    }
    let mut buf = vec![0u8; n];
    if input.read_exact(&mut buf).is_err() {
        return ReadMsg::Eof;
    }
    match serde_json::from_slice(&buf) {
        Ok(v) => ReadMsg::Msg(v),
        Err(_) => ReadMsg::BadJson,
    }
}

fn write_message(out: &mut impl Write, v: &Value) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(v).unwrap_or_default();
    if bytes.len() > 1 << 20 {
        bytes = serde_json::to_vec(&json!({ "ok": false, "error": "response too large" })).unwrap_or_default();
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)?;
    out.flush()
}

/// Fast HTTP client for popup status/control calls (`3 s` timeout so host never blocks past extension timeout).
fn fast_rpc_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder().proxy(None).timeout_global(Some(Duration::from_secs(3))).http_status_as_error(false).build().into()
    });
    &AGENT
}

/// A JSON-RPC call to the running program.
pub fn call(port: u16, token: &str, method: &str, mut params: Vec<Value>) -> Result<Value, String> {
    params.insert(0, json!(format!("token:{token}")));
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let text = fast_rpc_agent()
        .post(&format!("http://127.0.0.1:{port}/jsonrpc"))
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| e.to_string())?
        .into_body()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    match v.get("error") {
        Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
        None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
    }
}

#[cfg(windows)]
fn is_live_hyperdownload(pid: u32, expected_started: Option<u64>) -> bool {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(proc: *mut c_void, code: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(proc: *mut c_void, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
        fn GetProcessTimes(proc: *mut c_void, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // Never treat ERROR_ACCESS_DENIED (5) as alive: SYSTEM services reusing a stale PID after reboot return 5.
            return false;
        }
        let mut code: u32 = 0;
        let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
        let mut name_ok = false;
        if alive {
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                let path = String::from_utf16_lossy(&buf[..len as usize]);
                name_ok = path.to_ascii_lowercase().ends_with("\\hyperdownload.exe");
            }
        }
        let mut time_ok = true;
        if alive && name_ok && let Some(exp) = expected_started {
            let mut creation = FileTime::default();
            let mut exit_t = FileTime::default();
            let mut kernel_t = FileTime::default();
            let mut user_t = FileTime::default();
            time_ok = GetProcessTimes(h, &mut creation, &mut exit_t, &mut kernel_t, &mut user_t) != 0
                && ((u64::from(creation.high) << 32) | u64::from(creation.low)) == exp;
        }
        CloseHandle(h);
        alive && name_ok && time_ok
    }
}

/// Fast HTTP client used while polling for a cold-starting daemon (`2 s` timeout so one slow probe never burns the boot window).
fn ping_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder().proxy(None).timeout_global(Some(Duration::from_secs(2))).http_status_as_error(false).build().into()
    });
    &AGENT
}

fn ping_version(port: u16, token: &str) -> bool {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "aria2.getVersion", "params": [format!("token:{token}")] }).to_string();
    ping_agent()
        .post(&format!("http://127.0.0.1:{port}/jsonrpc"))
        .header("Content-Type", "application/json")
        .send(body)
        .ok()
        .and_then(|r| r.into_body().read_to_string().ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v.get("error").is_none())
}

fn running(data: &Path) -> Option<(u16, String)> {
    let v: Value = serde_json::from_slice(&std::fs::read(data.join("rpc.json")).ok()?).ok()?;
    #[cfg(windows)]
    if let Some(pid) = v.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) {
        let started = v.get("started").and_then(Value::as_u64);
        if !is_live_hyperdownload(pid, started) {
            return None;
        }
    }
    let port = u16::try_from(v.get("port")?.as_u64()?).ok()?;
    let token = v.get("token")?.as_str()?.to_string();
    ping_version(port, &token).then_some((port, token))
}

/// Spawns a detached GUI-less child process, falling back without `CREATE_BREAKAWAY_FROM_JOB`
/// when a restricted Windows job object denies breakaway with `ERROR_ACCESS_DENIED` (5).
fn spawn_detached(exe: &Path, args: &[&std::ffi::OsStr]) -> std::io::Result<std::process::Child> {
    let run = |breakaway: bool| {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args);
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 });
        }
        #[cfg(not(windows))]
        let _ = breakaway;
        cmd.spawn()
    };
    match run(true) {
        Err(e) if e.raw_os_error() == Some(5) => run(false),
        other => other,
    }
}

#[cfg(windows)]
struct StartupGuard(*mut std::ffi::c_void);

/// A batched JSON-RPC call returning the array of per-call `result` values (`Err` on transport failure).
fn call_batch(port: u16, token: &str, calls: &[(&str, Vec<Value>)]) -> Result<Vec<Result<Value, String>>, String> {
    let batch: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(idx, (method, params))| {
            let mut p = Vec::with_capacity(params.len() + 1);
            p.push(json!(format!("token:{token}")));
            p.extend(params.iter().cloned());
            json!({ "jsonrpc": "2.0", "id": idx + 1, "method": method, "params": p })
        })
        .collect();
    let text = fast_rpc_agent()
        .post(&format!("http://127.0.0.1:{port}/jsonrpc"))
        .header("Content-Type", "application/json")
        .send(serde_json::to_string(&batch).unwrap_or_default())
        .map_err(|e| e.to_string())?
        .into_body()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let Value::Array(arr) = serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())? else {
        return Err("invalid batch response".into());
    };
    Ok(arr
        .into_iter()
        .map(|v| match v.get("error") {
            Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        })
        .collect())
}

#[cfg(windows)]
fn startup_mutex_name(data: &Path) -> Vec<u16> {
    format!("Local\\HyperDownload.Startup.{:016x}\0", crate::hub::stable_path_hash(data)).encode_utf16().collect()
}

#[cfg(windows)]
impl StartupGuard {
    fn acquire(data: &Path) -> Option<Self> {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
            fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        }
        let name = startup_mutex_name(data);
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if h.is_null() {
                return None;
            }
            const WAIT_OBJECT_0: u32 = 0;
            const WAIT_ABANDONED: u32 = 0x80;
            let got = WaitForSingleObject(h, 35_000);
            if got != WAIT_OBJECT_0 && got != WAIT_ABANDONED {
                #[link(name = "kernel32")]
                unsafe extern "system" {
                    fn CloseHandle(handle: *mut c_void) -> i32;
                }
                CloseHandle(h);
                return None;
            }
            Some(StartupGuard(h))
        }
    }
}

#[cfg(windows)]
impl Drop for StartupGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ReleaseMutex(handle: *mut c_void) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// The running program, started first when it is not running.
pub fn connect(p: &Places) -> Result<(u16, String), String> {
    if let Some(r) = running(&p.data) {
        return Ok(r);
    }
    #[cfg(windows)]
    let _guard = match StartupGuard::acquire(&p.data) {
        Some(g) => g,
        None => {
            // Do not delete rpc.json or spawn a duplicate serve without the startup lock.
            return running(&p.data).ok_or_else(|| "HyperDownload is busy starting".to_string());
        }
    };
    // Re-check after acquiring the startup lock so concurrent callers do not spawn duplicate daemons.
    if let Some(r) = running(&p.data) {
        return Ok(r);
    }
    // Never delete rpc.json of a live HyperDownload daemon that is merely slow to answer (e.g. cold boot / AV scan).
    #[cfg(windows)]
    if let Ok(bytes) = std::fs::read(p.data.join("rpc.json"))
        && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        && let Some(pid) = v.get("pid").and_then(Value::as_u64).and_then(|x| u32::try_from(x).ok())
    {
        let started = v.get("started").and_then(Value::as_u64);
        if is_live_hyperdownload(pid, started) {
            let wait_until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < wait_until {
                std::thread::sleep(Duration::from_millis(200));
                if let Some(r) = running(&p.data) {
                    return Ok(r);
                }
            }
            if is_live_hyperdownload(pid, started) {
                return Err("HyperDownload is running but not responding yet".into());
            }
        }
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let _ = std::fs::create_dir_all(&p.data);
    let _ = std::fs::remove_file(p.data.join("rpc.json"));
    let args = [
        std::ffi::OsStr::new("serve"),
        std::ffi::OsStr::new("--data"),
        p.data.as_os_str(),
        std::ffi::OsStr::new("--downloads"),
        p.downloads.as_os_str(),
    ];
    spawn_detached(&exe, &args).map_err(|e| e.to_string())?;
    // Allow extra headroom on cold boot right after a PC restart while torrent DHT/state files load.
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(r) = running(&p.data) {
            return Ok(r);
        }
    }
    Err("HyperDownload did not start".into())
}

/// What the extension may hand over: a web link, or a magnet link (from the right-click menu).
fn is_addable(url: &str) -> bool {
    crate::rpc::is_http_url(url) || url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
}

/// Spawns a GUI child process (such as `rustyfiles.exe`) without `CREATE_NO_WINDOW` or `DETACHED_PROCESS`,
/// breaking away from a restricted job object when allowed and passing foreground permission when Windows permits it.
fn spawn_gui(exe: &Path, args: &[&std::ffi::OsStr]) -> std::io::Result<std::process::Child> {
    let run = |breakaway: bool| {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args);
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            if breakaway {
                cmd.creation_flags(CREATE_BREAKAWAY_FROM_JOB);
            }
        }
        #[cfg(not(windows))]
        let _ = breakaway;
        cmd.spawn()
    };
    let child = match run(true) {
        Err(e) if e.raw_os_error() == Some(5) => run(false),
        other => other,
    }?;
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn AllowSetForegroundWindow(pid: u32) -> i32;
        }
        unsafe {
            let _ = AllowSetForegroundWindow(child.id());
        }
    }
    Ok(child)
}

/// rustyfiles shows a download as a card of its Status Center (a running one takes the message to its window).
/// Returns `true` when rustyfiles was launched and did not immediately fail.
pub fn show_in_rustyfiles(p: &Places, gid: &str) -> bool {
    let Some(rf) = &p.rustyfiles else { return false };
    let flag = format!("--hd-follow={gid}");
    let Ok(mut child) = spawn_gui(rf, &[std::ffi::OsStr::new(&flag)]) else {
        return false;
    };
    // Give it a brief moment to detect an immediate startup crash (a normal forwarder exits with code 0).
    std::thread::sleep(Duration::from_millis(25));
    !matches!(child.try_wait(), Ok(Some(status)) if !status.success())
}

/// Strips control characters and clamps string length for safe IPC/notification display.
fn clean_toast_text(s: &str, max_chars: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max_chars).collect()
}

/// Asks rustyfiles to open a `.torrent` file or `magnet:` link interactively (folder + category prompt),
/// optionally carrying the originating web page URL via a validated `--hd-ref=` argument for URL category matching.
pub fn open_in_rustyfiles_with_ref(p: &Places, target: &str, source_page: Option<&str>) -> bool {
    let Some(rf) = &p.rustyfiles else { return false };
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 || trimmed.chars().any(|c| c.is_control()) {
        return false;
    }
    if trimmed.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
        && !trimmed.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"))
    {
        return false;
    }
    let flag = format!("--hd-open={trimmed}");
    let ref_flag = source_page.and_then(|raw| {
        let s = raw.trim();
        if s.is_empty() || s.len() > 2048 || s.chars().any(|c| c.is_control()) || !crate::rpc::is_http_url(s) {
            return None;
        }
        let has_userinfo = s
            .split_once("://")
            .is_some_and(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or("").contains('@'));
        (!has_userinfo).then(|| format!("--hd-ref={s}"))
    });
    let mut args: Vec<&std::ffi::OsStr> = vec![std::ffi::OsStr::new(&flag)];
    if let Some(ref rf_arg) = ref_flag {
        args.push(std::ffi::OsStr::new(rf_arg));
    }
    let Ok(mut child) = spawn_gui(rf, &args) else {
        return false;
    };
    std::thread::sleep(Duration::from_millis(25));
    !matches!(child.try_wait(), Ok(Some(status)) if !status.success())
}

/// Asks rustyfiles to open a `.torrent` file or `magnet:` link interactively (folder + category prompt).
#[allow(dead_code)]
pub fn open_in_rustyfiles(p: &Places, target: &str) -> bool {
    open_in_rustyfiles_with_ref(p, target, None)
}

/// Fires a native Windows toast notification via `rustyfiles.exe --hd-toast=<b64>` (which owns the registered AppUserModelID).
fn post_toast_ex(p: &Places, tag: &str, kind: &str, title: &str, body: &str, gid: Option<&str>, path: Option<&Path>) {
    if !p.notify {
        return;
    }
    let Some(rf) = &p.rustyfiles else { return };
    use base64::Engine as _;
    let payload = json!({
        "tag": clean_toast_text(tag, 64),
        "kind": clean_toast_text(kind, 24),
        "title": clean_toast_text(title, 120),
        "body": clean_toast_text(body, 256),
        "gid": gid.map(|g| clean_toast_text(g, 32)),
        "path": path.map(|x| x.display().to_string()),
        "sound": p.notify_sound,
        "onlyBackground": p.notify_only_background,
    });
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap_or_default());
    let flag = format!("--hd-toast={b64}");
    let _ = spawn_detached(rf, &[std::ffi::OsStr::new(&flag)]);
}

pub fn notify_finished(gid: &str, name: &str, size: u64, path: Option<&Path>) {
    let p = places();
    let size_txt = if size > 0 { format!(" · {}", fmt_size_short(size)) } else { String::new() };
    let body = format!("{name}{size_txt}");
    post_toast_ex(&p, &format!("hd-done-{gid}"), "done", "Download complete", &body, Some(gid), path);
}

pub fn notify_failed(gid: &str, name: &str, err: &str) {
    let p = places();
    let body = if err.is_empty() { name.to_string() } else { format!("{name} · {err}") };
    post_toast_ex(&p, &format!("hd-fail-{gid}"), "fail", "Download failed", &body, Some(gid), None);
}

fn safe_toast_name(url: &str) -> String {
    let no_q = url.split(['?', '#']).next().unwrap_or(url);
    let base = no_q.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or("download");
    base.chars().take(120).collect()
}

fn fmt_size_short(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{n} B")
    }
}

fn add(p: &Places, msg: &Value) -> Value {
    let Some(url) = msg.get("url").and_then(Value::as_str).filter(|u| is_addable(u)) else {
        return json!({ "ok": false, "error": "no http, https or magnet link" });
    };
    let source_page = msg
        .get("sourcePage")
        .or_else(|| msg.get("referer"))
        .and_then(Value::as_str);
    if p.rustyfiles.is_some() && url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:")) {
        if open_in_rustyfiles_with_ref(p, url, source_page) {
            return json!({ "ok": true });
        }
    }
    let (port, token) = match connect(p) {
        Ok(r) => r,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let mut headers = Vec::new();
    if let Some(c) = msg.get("cookie").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        headers.push(json!(format!("Cookie: {c}")));
    }
    if let Some(ua) = msg.get("userAgent").and_then(Value::as_str).filter(|u| !u.is_empty()) {
        headers.push(json!(format!("User-Agent: {ua}")));
    }
    let mut options = json!({ "dir": p.downloads.display().to_string(), "header": headers });
    if let Some(n) = msg.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
        options["out"] = json!(n);
    }
    if let Some(r) = msg.get("referer").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        options["referer"] = json!(r);
    }
    if let Some(f) = msg.get("finalUrl").and_then(Value::as_str).filter(|f| *f != url && crate::rpc::is_http_url(f)) {
        options["hd-fallback-uri"] = json!(f);
    }
    let incognito = msg.get("incognito").and_then(Value::as_bool) == Some(true);
    if incognito {
        options["hd-incognito"] = json!("true");
    }
    let start_paused = (p.ask_folder || p.existing_file != "rename" || p.recycle_bin_action != "redownload") && p.rustyfiles.is_some() && crate::rpc::is_http_url(url);
    if start_paused {
        options["pause"] = json!("true");
    }
    match call(port, &token, "aria2.addUri", vec![json!([url]), options]) {
        Ok(gid) => {
            let mut resumed = false;
            if let Some(g) = gid.as_str() {
                if let Ok(st) = call(port, &token, "aria2.tellStatus", vec![json!(g)]) {
                    resumed = st.get("hdResumed").and_then(Value::as_bool) == Some(true);
                }
                if !show_in_rustyfiles(p, g) && start_paused {
                    // Never leave a browser download stuck paused forever if rustyfiles could not be launched.
                    let _ = call(port, &token, "aria2.unpause", vec![json!(g)]);
                }
                if !incognito {
                    let disp_name = msg
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| safe_toast_name(url));
                    let size_txt = msg.get("size").and_then(Value::as_u64).filter(|&n| n > 0).map(|n| format!(" · {}", fmt_size_short(n))).unwrap_or_default();
                    let body = format!("{disp_name}{size_txt} → {}", p.downloads.display());
                    post_toast_ex(
                        p,
                        &format!("hd-start-{g}"),
                        if resumed { "resumed" } else { "start" },
                        if resumed { "Download resumed" } else { "Download started" },
                        &body,
                        Some(g),
                        Some(&p.downloads),
                    );
                }
            }
            json!({ "ok": true, "gid": gid, "resumed": resumed })
        }
        Err(e) => {
            let disp_name = msg
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| safe_toast_name(url));
            post_toast_ex(p, "hd-left", "left", "Left to the browser", &format!("{disp_name} · {e}"), None, None);
            json!({ "ok": false, "error": e })
        }
    }
}

/// Read-only status snapshot for the browser extension popup (does NOT start HyperDownload if it is stopped).
/// Prefers the single-shot `hd.popupStatus` RPC and falls back to the 3-call batch for older daemons.
fn status_cached(p: &Places, cached_rpc: &mut Option<(u16, String)>) -> Value {
    let try_popup = |port: u16, token: &str| -> Result<Value, String> {
        let v = call(port, token, "hd.popupStatus", vec![])?;
        Ok(v)
    };
    if cached_rpc.is_none() {
        *cached_rpc = running(&p.data);
    }
    if let Some((port, token)) = cached_rpc.clone() {
        if let Ok(v) = try_popup(port, &token) {
            return v;
        }
        *cached_rpc = running(&p.data);
        if let Some((np, nt)) = cached_rpc.clone()
            && let Ok(v) = try_popup(np, &nt)
        {
            return v;
        }
    }
    let calls = [
        ("aria2.tellActive", vec![]),
        ("aria2.tellWaiting", vec![json!(0), json!(20)]),
        ("aria2.tellStopped", vec![json!(0), json!(10)]),
    ];
    let results = cached_rpc.as_ref().and_then(|(pt, tk)| call_batch(*pt, tk, &calls).ok());
    let Some(results) = results else {
        return json!({ "ok": true, "running": false, "version": env!("CARGO_PKG_VERSION"), "active": 0, "speed": 0, "items": [] });
    };
    let num = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| x.as_u64())).unwrap_or(0);
    let mut items = Vec::new();
    let mut speed = 0u64;
    let mut active_count = 0usize;
    for (idx, res) in results.into_iter().enumerate() {
        let is_stopped = idx == 2;
        if let Ok(Value::Array(arr)) = res {
            for v in arr {
                if v.get("hdSeeding").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let st = v.get("status").and_then(Value::as_str).unwrap_or("");
                if is_stopped && st != "error" {
                    continue;
                }
                let sp = num(&v, "downloadSpeed");
                if st == "active" {
                    active_count += 1;
                    speed = speed.saturating_add(sp);
                }
                let name: String = v.get("hdTitle")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| v.pointer("/bittorrent/info/name").and_then(Value::as_str))
                    .or_else(|| v.pointer("/files/0/path").and_then(Value::as_str).and_then(|s| s.rsplit(['\\', '/']).next()))
                    .unwrap_or("download")
                    .chars()
                    .take(180)
                    .collect();
                let ended = v.get("hdEnded").and_then(Value::as_bool) == Some(true);
                let total = num(&v, "totalLength");
                let done = num(&v, "completedLength");
                let eta = v.get("hdEta").and_then(Value::as_u64).or_else(|| (sp > 0 && total > done).then(|| (total - done) / sp));
                let err_txt: String = v.get("errorMessage").and_then(Value::as_str).unwrap_or("").chars().take(240).collect();
                items.push(json!({
                    "gid": v.get("gid").and_then(Value::as_str).unwrap_or(""),
                    "name": name,
                    "status": st,
                    "done": done,
                    "total": total,
                    "speed": sp,
                    "eta": eta,
                    "error": err_txt,
                    "ended": ended,
                }));
            }
        }
    }
    items.truncate(8);
    json!({
        "ok": true,
        "running": true,
        "version": env!("CARGO_PKG_VERSION"),
        "active": active_count,
        "speed": speed,
        "items": items,
    })
}

fn control_cached(p: &Places, msg: &Value, cached_rpc: &mut Option<(u16, String)>) -> Value {
    if cached_rpc.is_none() {
        *cached_rpc = running(&p.data);
    }
    let Some((port, token)) = cached_rpc.clone() else {
        return json!({ "ok": false, "error": "HyperDownload is not running" });
    };
    let (method, params) = match msg.get("action").and_then(Value::as_str) {
        Some("pauseAll") => ("aria2.pauseAll", vec![]),
        Some("resumeAll") => ("aria2.unpauseAll", vec![]),
        Some("pause") => match msg.get("gid").and_then(Value::as_str) {
            Some(g) => ("aria2.pause", vec![json!(g)]),
            None => return json!({ "ok": false, "error": "missing gid" }),
        },
        Some("resume") => match msg.get("gid").and_then(Value::as_str) {
            Some(g) => ("aria2.unpause", vec![json!(g)]),
            None => return json!({ "ok": false, "error": "missing gid" }),
        },
        Some("dismiss") => match msg.get("gid").and_then(Value::as_str) {
            Some(g) => ("aria2.removeDownloadResult", vec![json!(g)]),
            None => return json!({ "ok": false, "error": "missing gid" }),
        },
        Some("setTurtle") => {
            let enabled = msg.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            ("hd.setTurtle", vec![json!({ "enabled": enabled })])
        }
        _ => return json!({ "ok": false, "error": "unknown action" }),
    };
    enum CallErr {
        Transport(String),
        Rpc(String),
    }
    let call_fast = |port: u16, token: &str, method: &str, mut params: Vec<Value>| -> Result<Value, CallErr> {
        params.insert(0, json!(format!("token:{token}")));
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
        let text = fast_rpc_agent()
            .post(&format!("http://127.0.0.1:{port}/jsonrpc"))
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(|e| CallErr::Transport(e.to_string()))?
            .into_body()
            .read_to_string()
            .map_err(|e| CallErr::Transport(e.to_string()))?;
        let v: Value = serde_json::from_str(&text).map_err(|e| CallErr::Transport(e.to_string()))?;
        match v.get("error") {
            Some(e) => Err(CallErr::Rpc(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string())),
            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        }
    };
    match call_fast(port, &token, method, params.clone()) {
        Ok(_) => json!({ "ok": true }),
        Err(CallErr::Rpc(e)) => json!({ "ok": false, "error": e }),
        Err(CallErr::Transport(_)) => {
            *cached_rpc = running(&p.data);
            if let Some((new_port, new_token)) = cached_rpc.clone() {
                match call_fast(new_port, &new_token, method, params) {
                    Ok(_) => json!({ "ok": true }),
                    Err(CallErr::Rpc(e)) => json!({ "ok": false, "error": e }),
                    Err(CallErr::Transport(e)) => {
                        *cached_rpc = None;
                        json!({ "ok": false, "error": e })
                    }
                }
            } else {
                json!({ "ok": false, "error": "HyperDownload is not running" })
            }
        }
    }
}

/// Opens HyperDownload's UI inside RustyFiles (`rustyfiles.exe --downloads`).
fn open_ui(p: &Places) -> Value {
    let Some(rf) = &p.rustyfiles else {
        return json!({ "ok": false, "error": "RustyFiles path not configured" });
    };
    let ok = spawn_gui(rf, &[std::ffi::OsStr::new("--downloads")]).is_ok();
    json!({ "ok": ok })
}

fn host_json_mtime() -> Option<std::time::SystemTime> {
    let p = std::env::current_exe().ok()?.parent()?.join("host.json");
    std::fs::metadata(p).ok()?.modified().ok()
}

/// Answers the browser's messages until it closes the pipe.
pub fn run() {
    let mut p = places();
    let mut last_mtime = host_json_mtime();
    let mut cached_rpc: Option<(u16, String)> = None;
    let (mut input, mut out) = (std::io::stdin().lock(), std::io::stdout().lock());
    loop {
        let msg = match read_message(&mut input) {
            ReadMsg::Msg(m) => m,
            ReadMsg::BadJson => {
                if write_message(&mut out, &json!({ "ok": false, "error": "invalid json" })).is_err() {
                    break;
                }
                continue;
            }
            ReadMsg::Eof => break,
        };
        let cur_mtime = host_json_mtime();
        if cur_mtime != last_mtime {
            p = places();
            last_mtime = cur_mtime;
        }
        let mut reply = match msg.get("type").and_then(Value::as_str) {
            Some("ping") => json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }),
            Some("status") => status_cached(&p, &mut cached_rpc),
            Some("control") => control_cached(&p, &msg, &mut cached_rpc),
            Some("add") => {
                if let Some(ev) = msg.get("extensionVersion").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 32) {
                    let _ = std::fs::write(p.data.join("extension.version"), ev.as_bytes());
                }
                add(&p, &msg)
            }
            Some("open") => open_ui(&p),
            _ => json!({ "ok": false, "error": "unknown message" }),
        };
        if let Some(req_id) = msg.get("_reqId").cloned()
            && let Some(obj) = reply.as_object_mut()
        {
            obj.insert("_reqId".into(), req_id);
        }
        if write_message(&mut out, &reply).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browsers_start_the_host_in_their_own_ways() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        assert!(is_native_host(&a(&["--native-host"])));
        assert!(is_native_host(&a(&["chrome-extension://pbnficneolckhnkmpagjimjbhjahcepa/", "--parent-window=0"])));
        // Firefox: the manifest's path, then the extension's id (an address or a braced id)
        assert!(is_native_host(&a(&["C:/Program Files/HD/native-host-firefox.json", "hyperdownload@gelenmedya"])));
        assert!(is_native_host(&a(&["C:/x/native-host-firefox.json", "{8f8d3c2a-0000-4000-8000-000000000000}"])));
        assert!(!is_native_host(&a(&[])));
        assert!(!is_native_host(&a(&["serve"])));
        assert!(!is_native_host(&a(&["continue", "x.hdpart.json"])));
        assert!(!is_native_host(&a(&["x.hdpart.json"])), "a json file alone is not a browser asking");
        assert!(!is_native_host(&a(&["magnet:?xt=urn:btih:abc"])));
    }

    #[test]
    fn safe_toast_name_strips_query_tokens() {
        assert_eq!(safe_toast_name("https://example.com/d/file.zip?v=secret_token#frag"), "file.zip");
        assert_eq!(safe_toast_name("https://example.com/?token=secret"), "download");
    }

    #[test]
    fn web_and_magnet_links_may_be_added() {
        assert!(is_addable("https://example.com/a.zip") && is_addable("http://example.com/a") && is_addable("magnet:?xt=urn:btih:abc") && is_addable("MAGNET:?xt=urn:btih:abc"));
        assert!(!is_addable("file:///C:/a.zip") && !is_addable("javascript:alert(1)") && !is_addable("blob:https://x/1") && !is_addable("magnet") && !is_addable(""));
    }

    #[test]
    fn messages_are_framed_by_their_length() {
        let mut buf = Vec::new();
        write_message(&mut buf, &json!({ "type": "ping" })).unwrap();
        assert_eq!(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize, buf.len() - 4);
        let back = match read_message(&mut std::io::Cursor::new(buf)) {
            ReadMsg::Msg(v) => v,
            _ => panic!("expected ReadMsg::Msg"),
        };
        assert_eq!(back["type"], "ping");
        // too long a frame is refused
        let mut big = (2u32 << 20).to_le_bytes().to_vec();
        big.extend(vec![b' '; 10]);
        assert!(matches!(read_message(&mut std::io::Cursor::new(big)), ReadMsg::Eof));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_zero_and_self_pid_as_live_daemon() {
        assert!(!is_live_hyperdownload(0, None));
        assert!(!is_live_hyperdownload(std::process::id(), None));
    }
}
