//! hyperdownload, the download manager add-on of rustyfiles.
//!
//!   hyperdownload serve [--data <folder>] [--downloads <folder>]
//!       The program rustyfiles starts: a local server on 127.0.0.1 (a free port) with the aria2-compatible JSON-RPC at `/jsonrpc`
//!       and the torrent engine's streams under `/api/...`. Its port and its secret are written to `<data>\rpc.json`.
//!   hyperdownload get <url> [folder]          one download on the command line (to try the engine)
//!   hyperdownload continue <file.hdpart.json> goes on with one
//!   hyperdownload <file.torrent | magnet:...> adds it to the running program (what "Open with" and magnet links run)
//!   hyperdownload --register / --unregister   the browser host, "Open with" for .torrent and the magnet: link, for this user
//!
//! A GUI-subsystem program: started by the shell, the browser or rustyfiles it opens no console window. From a terminal it joins
//! that terminal's console (see `console`), so the command line works as before.
#![windows_subsystem = "windows"]

mod console;
mod host;
mod hub;
mod launch;
#[cfg(any(windows, test))]
mod notify;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod win {
    pub mod activator;
    pub mod toast;
}
mod options;
mod player_routes;
mod players;
mod register;
mod rpc;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Request as HttpRequest, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use hd_engine::{Download, Phase, Request};
use hd_torrent::engine::{Engine, EngineConfig, StorageMode};

use crate::hub::Hub;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // the browser's host talks over its own pipes; everything else may print, and needs the terminal it was started from
    if host::is_native_host(&args) {
        host::run();
        return;
    }
    let has_console = console::attach();
    match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]),
        Some("--startup") => {
            // A browser or rustyfiles may already have started this session.
            let _ = host::connect(&host::places());
        }
        Some("--register") => match register::register() {
            Ok(r) => {
                println!("registered for Chrome, Edge, Brave, Chromium and Firefox: {}", r.manifest.display());
                println!("listed in Open with for .torrent files and in Settings > Default apps");
                println!("{}", if r.magnet { "handles magnet: links (nothing else did)" } else { "magnet: links are left to the program that handles them now" });
            }
            Err(e) => {
                console::fail(has_console, &format!("not registered: {e}"));
                std::process::exit(1);
            }
        },
        #[cfg(windows)]
        Some(win::activator::ARG) => {
            if let Some(action) = win::activator::receive(Duration::from_secs(10)) {
                win::toast::activate(&action);
            }
        }
        Some("--unregister" | "--uninstall") => {
            register::unregister();
            println!("unregistered");
        }
        Some(_) if !launch::targets(&args).is_empty() => std::process::exit(launch::run(&args, has_console)),
        Some("get") if args.len() >= 2 => {
            let dir = args.get(2).map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            follow(Download::start(Request { url: args[1].clone(), dir, ..Default::default() }));
        }
        Some("continue") if args.len() >= 2 => match Download::continue_from(std::path::Path::new(&args[1]), Request::default()) {
            Ok(d) => follow(d),
            Err(e) => {
                eprintln!("{}: {e}", args[1]);
                std::process::exit(2);
            }
        },
        _ => {
            console::fail(has_console, "hyperdownload serve [--data <folder>] [--downloads <folder>]\nhyperdownload get <url> [folder]\nhyperdownload continue <file.hdpart.json>\nhyperdownload <file.torrent | magnet:...>\nhyperdownload --register | --unregister\n\nhyperdownload is the download manager add-on of rustyfiles.");
            std::process::exit(2);
        }
    }
}

/// The value after `--name` among the arguments.
fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

#[cfg(windows)]
struct ServeLock(*mut std::ffi::c_void);

#[cfg(windows)]
impl ServeLock {
    fn acquire(data: &std::path::Path) -> Option<Self> {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
            fn GetLastError() -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        const ERROR_ALREADY_EXISTS: u32 = 183;
        let name: Vec<u16> = format!("Local\\HyperDownload.Serve.{:016x}\0", hub::stable_path_hash(data)).encode_utf16().collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
            if h.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return None;
            }
            Some(ServeLock(h))
        }
    }
}

#[cfg(windows)]
impl Drop for ServeLock {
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

fn serve(args: &[String]) {
    let places = host::places();
    let data = arg_value(args, "--data").map(PathBuf::from).unwrap_or(places.data);
    let downloads = arg_value(args, "--downloads").map(PathBuf::from).unwrap_or(places.downloads);
    let options = options::Options::read(&data);
    if let Err(e) = hub::ensure_dir(&data) {
        eprintln!("{}: {e}", data.display());
        std::process::exit(1);
    }
    #[cfg(windows)]
    let Some(_serve_lock) = ServeLock::acquire(&data) else {
        eprintln!("another hyperdownload instance is already using {}", data.display());
        return;
    };
    // Keep `.hdpart.json` resume metadata in private app data instead of cluttering Downloads.
    hd_engine::set_state_dir(data.join("state"));
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    rt.block_on(async move {
        let engine = match Engine::start(
            EngineConfig { data_dir: data.join("torrent"), default_download_dir: downloads.clone(), storage: StorageMode::Disk, listen_port: options.port() },
            Arc::new(|_| {}),
        )
        .await
        {
            Ok(e) => e,
            Err(e) => {
                eprintln!("the torrent engine did not start: {e:#}");
                std::process::exit(1);
            }
        };
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("a local port");
        let port = listener.local_addr().expect("its port").port();
        let _ = engine.port.set(port);
        let hub = Arc::new(Hub::new(secret(), secret(), data.clone(), downloads, engine.clone()));
        write_rpc_file(&data, port, &hub.token);
        // finished torrents keep seeding until their ratio or time limit
        hub.seeding.spawn();
        hub.spawn_queue();

        // RustyFiles owns toast notifications (`--hd-toast`), avoiding duplicate Windows toasts.
        let saver = hub.clone();
        tokio::spawn(async move {
            let mut tick: u64 = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tick = tick.wrapping_add(1);
                saver.poll_completions().await;
                if tick % 4 == 0 {
                    saver.prune_missing_seeding().await;
                }
                saver.prune_finished();
                saver.tick_turtle_schedule().await;
                if tick % 5 == 0 || saver.is_dirty() {
                    let s = saver.clone();
                    let _ = tokio::task::spawn_blocking(move || s.save_if_needed()).await;
                }
            }
        });

        let app = Router::new()
            .route("/jsonrpc", post(jsonrpc))
            // A 64 MiB torrent crosses the RPC boundary as base64.
            .layer(axum::extract::DefaultBodyLimit::max(86 << 20))
            .with_state(hub.clone())
            .merge(hd_torrent::server::router(engine))
            .merge(player_routes::routes(hub.clone()))
            .layer(middleware::from_fn_with_state((hub.clone(), port), guard));
        eprintln!("hyperdownload {} on 127.0.0.1:{port}", env!("CARGO_PKG_VERSION"));
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!("the server stopped: {e}");
        }
    });
}

/// 32 random bytes as hex: the secret every request carries.
fn secret() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(windows)]
fn current_process_creation_time() -> Option<u64> {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(proc: *mut c_void, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }
    unsafe {
        let mut creation = FileTime::default();
        let mut exit_t = FileTime::default();
        let mut kernel_t = FileTime::default();
        let mut user_t = FileTime::default();
        if GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit_t, &mut kernel_t, &mut user_t) == 0 {
            return None;
        }
        Some((u64::from(creation.high) << 32) | u64::from(creation.low))
    }
}

/// `<data>\rpc.json`: where rustyfiles finds the program (in the user's own local app data, which other users cannot read).
fn write_rpc_file(data: &std::path::Path, port: u16, token: &str) {
    #[cfg(windows)]
    let v = serde_json::json!({
        "port": port,
        "token": token,
        "pid": std::process::id(),
        "started": current_process_creation_time(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    #[cfg(not(windows))]
    let v = serde_json::json!({ "port": port, "token": token, "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
    let tmp = data.join(format!("rpc.json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, serde_json::to_vec_pretty(&v).unwrap_or_default()).is_ok() {
        if std::fs::rename(&tmp, data.join("rpc.json")).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Ends the program cleanly: pauses HTTP workers, waits up to 2 s off-thread for `.hdpart.json` flush,
/// saves `jobs.json`, pauses torrents, removes `rpc.json`.
pub async fn shutdown(hub: &Hub) {
    let _guard = hub.admission.lock().await;
    let jobs = hub.http_jobs();
    for job in &jobs {
        job.download.pause();
    }
    let downloads: Vec<Download> = jobs.into_iter().map(|j| j.download).collect();
    let _ = tokio::task::spawn_blocking(move || {
        for d in downloads {
            d.wait_stopped(Duration::from_secs(2));
        }
    })
    .await;
    hub.save();
    hub.torrent.shutdown().await;
    let _ = std::fs::remove_file(hub.data.join("rpc.json"));
    std::process::exit(0);
}

fn stream_target(path: &str) -> Option<(usize, usize)> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        ["api", "torrents", id, "stream", file] => Some((id.parse().ok()?, file.parse().ok()?)),
        ["hls", id, file, ..] => Some((id.parse().ok()?, file.parse().ok()?)),
        _ => None,
    }
}

fn query_token(query: Option<&str>) -> Option<&str> {
    query?.split('&').find_map(|kv| kv.strip_prefix("token="))
}

async fn guard(State((hub, port)): State<(Arc<Hub>, u16)>, req: HttpRequest, next: Next) -> Response {
    if let Err(status) = check_request(&req, port, &hub.token) {
        let is_read = matches!(req.method().as_str(), "GET" | "HEAD");
        let player_ok = status == StatusCode::UNAUTHORIZED
            && is_read
            && hub.links.token(&hub, req.uri().path()).is_some_and(|key| token_given(req.headers(), req.uri().query(), &key));
        let scoped_ok = status == StatusCode::UNAUTHORIZED
            && is_read
            && stream_target(req.uri().path()).is_some_and(|(id, file)| {
                let cand = req.headers().get("x-hd-token").and_then(|v| v.to_str().ok()).or_else(|| query_token(req.uri().query()));
                cand.is_some_and(|c| hd_engine::check::verify_scoped_stream_token(&hub.stream_token, id, file, c))
            });
        if !player_ok && !scoped_ok {
            return status.into_response();
        }
    }
    next.run(req).await
}

// Check the listener's address independently of Host. The player's WebView sends Origin on POST,
// while native clients usually omit it. Neither gets to skip the token.
fn check_request(req: &HttpRequest, port: u16, token: &str) -> Result<(), StatusCode> {
    let headers = req.headers();
    let address = format!("127.0.0.1:{port}");
    let mut hosts = headers.get_all(header::HOST).iter();
    let host_ok = hosts.next().and_then(|h| h.to_str().ok()).is_some_and(|h| h == address || h == format!("localhost:{port}"));
    if !host_ok || hosts.next().is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if let Some(origin) = origins.next() {
        if origin.as_bytes() != format!("http://{address}").as_bytes() || origins.next().is_some() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    // JSON-RPC checks the first parameter of each call, including calls in a batch.
    if req.uri().path() != "/jsonrpc" && !token_given(headers, req.uri().query(), token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

fn token_given(headers: &HeaderMap, query: Option<&str>, token: &str) -> bool {
    let in_header = headers.get("x-hd-token").and_then(|v| v.to_str().ok()) == Some(token);
    let in_query = query.is_some_and(|q| q.split('&').any(|kv| kv.strip_prefix("token=") == Some(token)));
    in_header || in_query
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use axum::body::Body;

    const OWN: &str = "http://127.0.0.1:4711";

    fn post() -> axum::http::request::Builder {
        axum::http::Request::post("/api/torrents/1/position").header(header::HOST, "127.0.0.1:4711")
    }

    #[test]
    fn the_player_and_native_clients_need_the_token() {
        let player = post().header(header::ORIGIN, OWN).header("x-hd-token", "secret").body(Body::empty()).unwrap();
        assert_eq!(check_request(&player, 4711, "secret"), Ok(()));
        let native = post().uri("/api/state?token=secret").body(Body::empty()).unwrap();
        assert_eq!(check_request(&native, 4711, "secret"), Ok(()));
        let missing = post().header(header::ORIGIN, OWN).body(Body::empty()).unwrap();
        assert_eq!(check_request(&missing, 4711, "secret"), Err(StatusCode::UNAUTHORIZED));
        assert_eq!(check_request(&player, 4711, "different"), Err(StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn only_the_listener_origin_is_allowed_even_with_the_token() {
        for origin in ["http://127.0.0.1:4712", "http://localhost:4711", "https://127.0.0.1:4711", "https://example.org", "null"] {
            let req = post().header(header::ORIGIN, origin).header("x-hd-token", "secret").body(Body::empty()).unwrap();
            assert_eq!(check_request(&req, 4711, "secret"), Err(StatusCode::FORBIDDEN), "{origin}");
        }
        let duplicate = post().header(header::ORIGIN, OWN).header(header::ORIGIN, OWN).header("x-hd-token", "secret").body(Body::empty()).unwrap();
        assert_eq!(check_request(&duplicate, 4711, "secret"), Err(StatusCode::FORBIDDEN));
        let wrong_host = axum::http::Request::post("/jsonrpc").header(header::HOST, "example.org:4711").header(header::ORIGIN, OWN).body(Body::empty()).unwrap();
        assert_eq!(check_request(&wrong_host, 4711, "secret"), Err(StatusCode::FORBIDDEN));
    }
}

async fn jsonrpc(State(hub): State<Arc<Hub>>, body: bytes::Bytes) -> Response {
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(v) => axum::Json(rpc::handle(&hub, v).await).into_response(),
        Err(e) => axum::Json(serde_json::json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("Parse error: {e}") } })).into_response(),
    }
}

/// The command line's download: its progress on one line until it ends.
fn follow(download: Download) {
    loop {
        let s = download.status();
        match &s.phase {
            Phase::Done(path) => {
                println!("\ndone: {}", path.display());
                return;
            }
            Phase::Failed(e) => {
                eprintln!("\nfailed: {e}");
                std::process::exit(1);
            }
            Phase::Paused | Phase::Cancelled => return,
            _ => {
                let total = s.total.map(|t| format!("{:.1} MB", t as f64 / 1e6)).unwrap_or_else(|| "?".into());
                eprint!("\r{} {:.1} MB / {total} · {:.1} MB/s · {} connections   ", s.name.as_deref().unwrap_or("…"), s.done as f64 / 1e6, s.speed as f64 / 1e6, s.connections);
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
