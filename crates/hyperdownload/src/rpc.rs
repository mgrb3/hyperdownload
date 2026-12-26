//! The aria2-compatible JSON-RPC (https://aria2.github.io/manual/en/html/aria2c.html#rpc-interface): what rustyfiles (or any aria2
//! front end) speaks to the program. The first parameter of every call is `"token:<secret>"`. Numbers in answers are strings, as
//! aria2 sends them. HyperDownload's own calls start with `hd.`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hd_engine::{Phase, Request};
use hd_torrent::engine::{AddOptions, AddSource, Pending, TorrentView};
use hd_torrent::seeding::{Limits, Overrides};
use serde_json::{Value, json};

use crate::hub::{self, ADDING, Hub, Named, TORRENT, gid_of, gid_text};

type Fail = (i64, String);

fn bad(msg: impl Into<String>) -> Fail {
    (1, msg.into())
}

pub async fn handle(hub: &Arc<Hub>, body: Value) -> Value {
    match body {
        Value::Array(calls) => {
            const MAX_BATCH: usize = 64;
            if calls.len() > MAX_BATCH {
                return json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": format!("batch too large (max {MAX_BATCH})") }
                });
            }
            let mut out = Vec::with_capacity(calls.len());
            for c in calls {
                out.push(one(hub, c).await);
            }
            Value::Array(out)
        }
        call => one(hub, call).await,
    }
}

async fn one(hub: &Arc<Hub>, call: Value) -> Value {
    let id = call.get("id").cloned().unwrap_or(Value::Null);
    let method = call.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut params: Vec<Value> = call.get("params").and_then(Value::as_array).cloned().unwrap_or_default();
    let authorised = match params.first().and_then(Value::as_str).and_then(|t| t.strip_prefix("token:")) {
        Some(t) if constant_time_eq(t.as_bytes(), hub.token.as_bytes()) => {
            params.remove(0);
            true
        }
        _ => false,
    };
    let result = if method == "system.listMethods" {
        Ok(json!(METHODS))
    } else if !authorised {
        Err((1, "Unauthorized".to_string()))
    } else {
        dispatch(hub, &method, &params).await
    };
    match result {
        Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
        Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    }
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn is_http_url(u: &str) -> bool {
    u.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) || u.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

pub(crate) fn is_blocked_url(u: &str) -> bool {
    hd_engine::is_blocked_url(u)
}

pub(crate) fn validate_dir(raw: &str) -> Result<PathBuf, Fail> {
    if raw.contains('\0') {
        return Err(bad("invalid directory path"));
    }
    let trimmed_raw = raw.trim();
    let norm_raw = trimmed_raw.replace('/', "\\");
    let lower_raw = norm_raw.to_ascii_lowercase();
    if lower_raw.starts_with(r"\\?\") || lower_raw.starts_with(r"\\.\") {
        return Err(bad("device paths are not allowed"));
    }
    if lower_raw.starts_with(r"\\") {
        return Err(bad("UNC network and administrative share paths are not allowed"));
    }
    let p = PathBuf::from(trimmed_raw);
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(bad("destination directory must be an absolute path without '..'"));
    }
    #[cfg(windows)]
    {
        let mut probe = p.clone();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !probe.exists() {
            let Some(name) = probe.file_name() else { break };
            tail.push(name.to_os_string());
            if !probe.pop() {
                break;
            }
        }
        let mut resolved = std::fs::canonicalize(&probe).unwrap_or(probe);
        for seg in tail.into_iter().rev() {
            resolved.push(seg);
        }
        let res_str = resolved.to_string_lossy();
        let res_str = res_str.strip_prefix(r"\\?\").unwrap_or(&res_str);
        let norm = res_str.replace('/', "\\").to_ascii_lowercase();
        let trimmed = norm.trim_end_matches('\\');
        let is_under = |prefix: &str| {
            let pref = prefix.replace('/', "\\").to_ascii_lowercase();
            let pref = pref.trim_end_matches('\\');
            !pref.is_empty() && (trimmed == pref || trimmed.starts_with(&format!("{pref}\\")))
        };
        let mut blocked = (trimmed.len() == 2 && trimmed.as_bytes()[1] == b':')
            || is_under(r"c:\windows")
            || is_under(r"c:\program files")
            || is_under(r"c:\program files (x86)")
            || trimmed.contains(r"\microsoft\windows\start menu")
            || trimmed.contains(r"\programdata\microsoft\windows\start menu");
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
            && is_under(&exe_dir.to_string_lossy())
        {
            blocked = true;
        }
        let default_data = crate::hub::default_data_dir();
        if is_under(&default_data.to_string_lossy()) {
            blocked = true;
        }
        if let Ok(lad) = std::env::var("LOCALAPPDATA")
            && is_under(&format!(r"{lad}\rustyfiles\hyperdownload"))
        {
            blocked = true;
        }
        if let Ok(ad) = std::env::var("APPDATA")
            && is_under(&format!(r"{ad}\Microsoft\Windows\Start Menu"))
        {
            blocked = true;
        }
        for var in ["SystemRoot", "WINDIR", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(val) = std::env::var(var)
                && is_under(&val)
            {
                blocked = true;
            }
        }
        if let Ok(pd) = std::env::var("ProgramData")
            && is_under(&format!(r"{pd}\Microsoft\Windows\Start Menu"))
        {
            blocked = true;
        }
        if blocked {
            return Err(bad("destination directory is a protected system folder"));
        }
    }
    Ok(p)
}

const METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.addTorrent",
    "aria2.remove",
    "aria2.forceRemove",
    "aria2.pause",
    "aria2.forcePause",
    "aria2.pauseAll",
    "aria2.unpause",
    "aria2.unpauseAll",
    "aria2.forceStart",
    "aria2.changePosition",
    "aria2.tellStatus",
    "aria2.getFiles",
    "aria2.tellActive",
    "aria2.tellWaiting",
    "aria2.tellStopped",
    "aria2.changeOption",
    "aria2.changeGlobalOption",
    "aria2.getOption",
    "aria2.getGlobalOption",
    "aria2.getGlobalStat",
    "aria2.removeDownloadResult",
    "aria2.getVersion",
    "aria2.shutdown",
    "aria2.forceShutdown",
    "system.listMethods",
    "hd.state",
    "hd.list",
    "hd.matchPaths",
    "hd.popupStatus",
    "hd.peers",
    "hd.trackers",
    "hd.torrentMeta",
    "hd.reannounce",
    "hd.addTrackers",
    "hd.choices",
    "hd.claimChoice",
    "hd.previewStatus",
    "hd.discardPreview",
    "hd.acceptPreview",
    "hd.disk",
    "hd.choose",
    "hd.streamUrl",
    "hd.setFilePriority",
    "hd.setFilePriorities",
    "hd.setFiles",
    "hd.setSequential",
    "hd.probe",
    "hd.setUrl",
    "hd.removeWithFiles",
    "hd.getProxy",
    "hd.setProxy",
    "hd.testProxy",
    "hd.getTurtle",
    "hd.setTurtle",
];

fn param_gid(params: &[Value], i: usize) -> Result<u64, Fail> {
    params.get(i).and_then(Value::as_str).and_then(gid_of).ok_or_else(|| bad("a GID is needed"))
}

fn opt_str(options: &Value, key: &str) -> Option<String> {
    options.get(key).and_then(Value::as_str).map(str::to_string)
}

fn flag(options: &Value, key: &str) -> bool {
    options[key] == true || options[key] == "true"
}

fn force_on_add(options: &Value) -> bool {
    flag(options, "hd-force-start") || options["hd-queue"] == false || options["hd-queue"] == "false"
}

fn add_options(options: &Value) -> AddOptions {
    let skip_ask = flag(options, "hd-skip-ask");
    let ask_dir = flag(options, "hd-ask-dir");
    let ask = if skip_ask { false } else if ask_dir { true } else { flag(options, "hd-ask") };
    AddOptions {
        dir: opt_str(options, "dir").map(PathBuf::from),
        sort_by_kind: flag(options, "hd-sort-by-kind"),
        use_suggested: false,
        paused: flag(options, "pause"),
        preview: flag(options, "hd-preview"),
        ask,
    }
}

fn destination(hub: &Hub, options: &Value) -> AddOptions {
    let mut add = add_options(options);
    if add.dir.is_none() {
        add.dir = Some(hub.options.folder(&hub.downloads));
        if options.get("hd-sort-by-kind").is_none() {
            add.sort_by_kind = hub.options.sort_by_kind();
        }
    }
    add
}

fn choice(p: &Pending) -> Value {
    let Some(c) = &p.choice else { return Value::Null };
    json!({
        "gid": gid_text(ADDING | p.key),
        "name": p.name,
        "dir": p.options().dir,
        "paused": p.options().paused,
        "files": c.files.iter().map(|f| json!({ "index": (f.idx + 1).to_string(), "path": f.name, "length": f.len.to_string(), "kind": f.kind })).collect::<Vec<_>>(),
        "suggested": c.suggested.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>(),
    })
}

pub(crate) async fn dispatch(hub: &Arc<Hub>, method: &str, params: &[Value]) -> Result<Value, Fail> {
    if matches!(
        method,
        "aria2.addUri"
            | "aria2.addTorrent"
            | "hd.acceptPreview"
            | "hd.choose"
            | "aria2.pause"
            | "aria2.forcePause"
            | "aria2.pauseAll"
            | "aria2.unpause"
            | "aria2.unpauseAll"
            | "aria2.forceStart"
            | "aria2.changePosition"
            | "aria2.remove"
            | "aria2.forceRemove"
            | "hd.removeWithFiles"
            | "aria2.changeGlobalOption"
            | "hd.setTurtle"
    ) {
        let _guard = hub.admission.lock().await;
        hub.resolve_additions();
        let result = call_method(hub, method, params).await;
        hub.advance().await;
        return result;
    }
    call_method(hub, method, params).await
}

fn add_torrent(hub: &Hub, source: AddSource, options: &Value) -> Result<Value, Fail> {
    let seed = Overrides::from_options(options).map_err(bad)?;
    let rate = crate::options::job_rate(options).map_err(bad)?;
    let mut dest = destination(hub, options);
    if let Some(d) = opt_str(options, "dir").filter(|s| !s.trim().is_empty()) {
        dest.dir = Some(validate_dir(&d)?);
    }
    let key = hub.torrent.add_with(source, dest);
    if !flag(options, "hd-preview") {
        hub.note_addition(key, force_on_add(options), rate, flag(options, "hd-from-sheet"));
    }
    hub.seeding.note_pending(key, seed);
    Ok(json!(gid_text(ADDING | key)))
}

fn torrent_id_of(hub: &Hub, gid: u64) -> Result<usize, Fail> {
    match hub::named(gid) {
        Named::Torrent(id) => Ok(id),
        Named::Adding(key) => hub.torrent.resolved(key).ok_or_else(|| bad("Waiting for torrent metadata.")),
        Named::Http(_) => Err(bad("A torrent GID is required.")),
    }
}

fn turtle_json(hub: &Hub) -> Value {
    let (dl, ul) = hub.options.alt_limits();
    let sched = hub.options.turtle_schedule();
    json!({
        "enabled": hub.options.slow_mode(),
        "downloadLimit": dl,
        "uploadLimit": ul,
        "scheduleEnabled": sched.enabled,
        "scheduleStart": sched.start_min,
        "scheduleEnd": sched.end_min,
        "scheduleDays": sched.days,
    })
}

async fn call_method(hub: &Arc<Hub>, method: &str, params: &[Value]) -> Result<Value, Fail> {
    let empty = json!({});
    match method {
        "aria2.getVersion" => Ok(json!({ "version": env!("CARGO_PKG_VERSION"), "enabledFeatures": ["BitTorrent", "HTTPS", "HyperDownload"] })),
        "aria2.addUri" => {
            let uris = params.first().and_then(Value::as_array).ok_or_else(|| bad("addUri needs a list of URIs"))?;
            let uri = uris.first().and_then(Value::as_str).ok_or_else(|| bad("no URI"))?.trim().to_string();
            let options = params.get(1).unwrap_or(&empty);
            if uri.to_ascii_lowercase().starts_with("magnet:") {
                return add_torrent(hub, AddSource::Url(uri), options);
            }
            if !is_http_url(&uri) {
                return Err(bad("only http, https and magnet links"));
            }
            #[cfg(not(test))]
            if is_blocked_url(&uri) {
                return Err(bad("local or loopback URLs are not allowed"));
            }
            let has_ctl = |s: &str| s.chars().any(char::is_control);
            let mut cookie = None;
            let mut user_agent = opt_str(options, "user-agent");
            if let Some(ua) = user_agent.as_deref()
                && has_ctl(ua)
            {
                return Err(bad("invalid control character in User-Agent header"));
            }
            let referer = opt_str(options, "referer");
            if let Some(r) = referer.as_deref()
                && has_ctl(r)
            {
                return Err(bad("invalid control character in Referer header"));
            }
            if let Some(headers) = options.get("header").and_then(Value::as_array) {
                for h in headers.iter().filter_map(Value::as_str) {
                    if let Some((k, v)) = h.split_once(':') {
                        let name = k.trim();
                        let val = v.trim();
                        if has_ctl(name) || has_ctl(val) {
                            return Err(bad("invalid control character in header"));
                        }
                        match name.to_ascii_lowercase().as_str() {
                            "cookie" => cookie = Some(val.to_string()),
                            "user-agent" => user_agent = Some(val.to_string()),
                            _ => {}
                        }
                    }
                }
            }
            let connections = options
                .get("split")
                .or_else(|| options.get("max-connection-per-server"))
                .and_then(|n| n.as_str().and_then(|s| s.parse().ok()).or_else(|| n.as_u64().map(|n| n as usize)))
                .unwrap_or_else(|| hub.options.connections());
            let add = destination(hub, options);
            let mut dir = match opt_str(options, "dir").filter(|s| !s.trim().is_empty()) {
                Some(d) => validate_dir(&d)?,
                None => add.dir.unwrap_or_else(|| hub.downloads.clone()),
            };
            if add.sort_by_kind {
                let name = opt_str(options, "out").or_else(|| hd_engine::names::from_url(&uri));
                if let Some(kind) = name.as_deref().and_then(hd_torrent::folders::by_kind) {
                    dir.push(kind);
                }
            }
            let _ = hub::ensure_dir(&dir);
            let sha256 = match opt_str(options, "checksum") {
                Some(c) => {
                    let Some((k, v)) = c.split_once('=') else {
                        return Err(bad("checksum must be formatted as sha-256=<64 hex chars>"));
                    };
                    if !k.trim().eq_ignore_ascii_case("sha-256") {
                        return Err(bad("only sha-256 checksums are supported"));
                    }
                    let h = v.trim();
                    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(bad("SHA-256 checksum must be 64 hex characters"));
                    }
                    Some(h.to_ascii_lowercase())
                }
                None => None,
            };
            let fallback_url = opt_str(options, "hd-fallback-uri").filter(|u| is_http_url(u) && !is_blocked_url(u));
            let incognito = flag(options, "hd-incognito");
            let start_paused = flag(options, "pause");
            let force = force_on_add(options);
            let rate = crate::options::job_rate(options).map_err(bad)?.unwrap_or(0);
            let out_name = opt_str(options, "out");
            let req = Request {
                url: uri.clone(),
                dir,
                name: out_name,
                referer,
                cookie,
                user_agent,
                connections,
                sha256,
                fallback_url,
                original_url: None,
                incognito,
            };
            if let Some(active_gid) = hub.find_active_http(&uri, req.fallback_url.as_deref(), req.name.as_deref(), &req.dir, start_paused) {
                return Ok(json!(gid_text(active_gid)));
            }
            if let Some(existing_gid) = hub.find_resumable_http(&uri, req.fallback_url.as_deref(), req.name.as_deref(), &req.dir, start_paused)
                && let Some(d) = hub.http(existing_gid)
            {
                let _ = hub.update_http_for_resume(existing_gid, req);
                hub.mark_resumed(existing_gid);
                let has_progress = d.status().done > 0;
                if start_paused && !has_progress {
                    hub.set_user_paused(existing_gid, true);
                    d.set_awaiting_dir(true);
                    hub.dequeue(existing_gid, false);
                } else {
                    hub.set_user_paused(existing_gid, false);
                    d.set_awaiting_dir(false);
                    hub.enqueue(existing_gid, force);
                }
                hub.save();
                return Ok(json!(gid_text(existing_gid)));
            }
            let gid = hub.add_http(req, start_paused, force, rate, flag(options, "hd-from-sheet"));
            Ok(json!(gid_text(gid)))
        }
        "aria2.addTorrent" => {
            use base64::Engine as _;
            let b64 = params.first().and_then(Value::as_str).ok_or_else(|| bad("addTorrent needs the torrent file in base64"))?;
            let data = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| bad(format!("not base64: {e}")))?;
            let options = params.get(2).unwrap_or(&empty);
            let source = AddSource::Bytes { name: opt_str(options, "out").unwrap_or_else(|| "torrent".into()), data: data.into() };
            add_torrent(hub, source, options)
        }
        "aria2.tellStatus" => status_of(hub, param_gid(params, 0)?).ok_or_else(|| bad("no such download")),
        "aria2.getFiles" => status_of(hub, param_gid(params, 0)?).and_then(|s| s.get("files").cloned()).ok_or_else(|| bad("no such download")),
        "aria2.tellActive" => Ok(Value::Array(all(hub).into_iter().filter(|s| s["status"] == "active").collect())),
        "aria2.tellWaiting" => {
            let mut waiting: Vec<_> = all(hub).into_iter().filter(|s| s["status"] == "paused" || s["status"] == "waiting").collect();
            waiting.sort_by_key(|s| s["hdQueuePosition"].as_u64().unwrap_or(u64::MAX));
            Ok(window(waiting, params))
        }
        "aria2.changePosition" => {
            let gid = param_gid(params, 0)?;
            let offset = params.get(1).and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok())).ok_or_else(|| bad("Expected a position."))?;
            let how = params.get(2).and_then(Value::as_str).unwrap_or_default();
            Ok(json!(hub.change_position(gid, offset, how).map_err(bad)?))
        }
        "aria2.tellStopped" => Ok(window(all(hub).into_iter().filter(|s| matches!(s["status"].as_str(), Some("complete" | "error" | "removed"))).collect(), params)),
        "aria2.pause" | "aria2.forcePause" => {
            let gid = param_gid(params, 0)?;
            match hub::named(gid) {
                Named::Http(g) => {
                    let d = hub.http(g).ok_or_else(|| bad("no such download"))?;
                    hub.set_user_paused(g, true);
                    d.pause();
                }
                Named::Torrent(id) => hub.torrent.pause_torrent(id).await.map_err(|e| bad(e.to_string()))?,
                Named::Adding(key) => match hub.torrent.resolved(key) {
                    Some(id) => hub.torrent.pause_torrent(id).await.map_err(|e| bad(e.to_string()))?,
                    None => return Err(bad("the torrent is still being added")),
                },
            }
            hub.dequeue(hub.canonical(gid), false);
            hub.save();
            Ok(json!(gid_text(gid)))
        }
        "aria2.pauseAll" => {
            for j in hub.http_jobs() {
                if matches!(j.download.phase(), Phase::Starting | Phase::Running) {
                    hub.set_user_paused(j.gid, true);
                    j.download.pause();
                    hub.dequeue(j.gid, false);
                }
            }
            for t in hub.torrent.list() {
                if t.state == "live" && !t.finished {
                    let _ = hub.torrent.pause_torrent(t.id).await;
                    hub.dequeue(TORRENT | t.id as u64, false);
                }
            }
            hub.save();
            Ok(json!("OK"))
        }
        "aria2.unpauseAll" => {
            for j in hub.http_jobs() {
                if matches!(j.download.phase(), Phase::Paused) && !j.download.awaiting_dir() {
                    hub.set_user_paused(j.gid, false);
                    hub.enqueue(j.gid, false);
                }
            }
            for t in hub.torrent.list() {
                if t.state == "paused" && !t.finished {
                    hub.enqueue(TORRENT | t.id as u64, false);
                }
            }
            hub.save();
            Ok(json!("OK"))
        }
        "aria2.unpause" | "aria2.forceStart" => {
            let gid = param_gid(params, 0)?;
            let actual = hub.canonical(gid);
            let force = method == "aria2.forceStart";
            match hub::named(actual) {
                Named::Http(g) => {
                    let job = hub.http(g).or_else(|| hub.retry_http(g)).ok_or_else(|| bad("no such download"))?;
                    hub.set_user_paused(g, false);
                    job.set_awaiting_dir(false);
                    if matches!(job.phase(), Phase::Paused | Phase::Failed(_)) {
                        hub.enqueue(g, force);
                    }
                }
                Named::Torrent(id) => {
                    let handle = hub.torrent.handle(id).map_err(|e| bad(e.to_string()))?;
                    let stats = handle.stats();
                    hub.seeding.resume(&handle.info_hash().as_string());
                    if handle.is_paused() || stats.error.is_some() {
                        hub.enqueue(actual, force || stats.finished);
                    }
                }
                Named::Adding(key) => {
                    hub.torrent.retry_pending(key).map_err(|e| bad(e.to_string()))?;
                }
            }
            hub.save();
            Ok(json!(gid_text(gid)))
        }
        "aria2.remove" | "aria2.forceRemove" => {
            let gid = param_gid(params, 0)?;
            hub.dequeue(hub.canonical(gid), true);
            if let Some(hash) = torrent_hash(hub, gid) {
                hub.seeding.forget(&hash);
            }
            match hub::named(gid) {
                Named::Http(g) => match hub.http(g) {
                    Some(d) => {
                        d.cancel();
                        if matches!(d.status().phase, Phase::Done(_) | Phase::Failed(_) | Phase::Cancelled) {
                            let _ = hub.forget(gid);
                        }
                    }
                    None => {
                        if !hub.forget(gid) {
                            return Err(bad("no such download"));
                        }
                    }
                },
                Named::Torrent(id) => {
                    hub.torrent.remove(id, false).await.map_err(|e| bad(e.to_string()))?;
                }
                Named::Adding(key) => match hub.torrent.resolved(key) {
                    Some(id) => {
                        hub.torrent.remove(id, false).await.map_err(|e| bad(e.to_string()))?;
                    }
                    None => hub.torrent.dismiss_pending(key),
                },
            }
            hub.save();
            Ok(json!(gid_text(gid)))
        }
        "hd.removeWithFiles" => {
            let gid = param_gid(params, 0)?;
            hub.dequeue(hub.canonical(gid), true);
            if let Some(hash) = torrent_hash(hub, gid) {
                hub.seeding.forget(&hash);
            }
            match hub::named(gid) {
                Named::Http(g) => match hub.http(g) {
                    Some(d) => d.cancel(),
                    None => {
                        if !hub.forget(gid) {
                            return Err(bad("no such download"));
                        }
                    }
                },
                Named::Torrent(id) => {
                    hub.torrent.remove(id, true).await.map_err(|e| bad(e.to_string()))?;
                }
                Named::Adding(key) => match hub.torrent.resolved(key) {
                    Some(id) => {
                        hub.torrent.remove(id, true).await.map_err(|e| bad(e.to_string()))?;
                    }
                    None => hub.torrent.dismiss_pending(key),
                },
            }
            hub.save();
            Ok(json!(gid_text(gid)))
        }
        "aria2.removeDownloadResult" => {
            let gid = param_gid(params, 0)?;
            if hub.forget(gid) {
                return Ok(json!("OK"));
            }
            match hub::named(gid) {
                Named::Adding(key) => {
                    hub.torrent.dismiss_pending(key);
                    Ok(json!("OK"))
                }
                Named::Torrent(id)
                    if hub.torrent.view(id, false).is_some_and(|v| v.state == "error" || v.error.is_some()) =>
                {
                    let _ = hub.torrent.remove(id, false).await;
                    Ok(json!("OK"))
                }
                _ => Err(bad("the download is still going")),
            }
        }
        "aria2.changeOption" => {
            let gid = param_gid(params, 0)?;
            let options = params.get(1).unwrap_or(&empty);
            let seed = Overrides::from_options(options).map_err(bad)?;
            if let Some(rate) = crate::options::job_rate(options).map_err(bad)? {
                let _guard = hub.admission.lock().await;
                hub.resolve_additions();
                hub.set_limit(gid, rate).map_err(bad)?;
                hub.advance().await;
            }
            match (torrent_hash(hub, gid), hub::named(gid)) {
                (Some(hash), _) => hub.seeding.set_for(&hash, seed),
                (None, Named::Adding(key)) => hub.seeding.note_pending(key, seed),
                _ => {}
            }
            if let (Named::Http(g), Some(dir)) = (hub::named(gid), opt_str(options, "dir").filter(|s| !s.trim().is_empty())) {
                let p = validate_dir(&dir)?;
                let _ = hub::ensure_dir(&p);
                hub.set_http_dir(g, p);
            }
            if let (Named::Torrent(id), Some(sel)) = (hub::named(gid), opt_str(options, "select-file")) {
                let files: Vec<usize> = sel.split(',').filter_map(|n| n.trim().parse::<usize>().ok()).filter(|n| *n > 0).map(|n| n - 1).collect();
                hub.torrent.select_files(id, &files, true).await.map_err(|e| bad(e.to_string()))?;
                let _ = hub.torrent.apply_priorities(id).await;
            }
            Ok(json!("OK"))
        }
        "aria2.changeGlobalOption" => {
            let options = params.first().unwrap_or(&empty);
            if !options.is_object() {
                return Err(bad("Expected an options object."));
            }
            let hub = hub.clone();
            let options = options.clone();
            tokio::task::spawn_blocking(move || {
                hub.options.change(&hub.data, &options)?;
                hub.options.apply(&hub.torrent, &hub.seeding);
                Ok::<_, String>(())
            })
            .await
            .map_err(|e| bad(e.to_string()))?
            .map_err(bad)?;
            Ok(json!("OK"))
        }
        "aria2.getGlobalOption" => Ok(hub.options.export(global_options(hub.seeding.defaults(), &hub.downloads))),
        "aria2.getOption" => {
            let gid = param_gid(params, 0)?;
            let mut options = torrent_hash(hub, gid).map(|hash| seed_options(hub.seeding.limits(&hash))).unwrap_or_else(|| json!({}));
            options["max-download-limit"] = json!(hub.limit(gid).to_string());
            Ok(options)
        }
        "aria2.getGlobalStat" => Ok(global_stat(&all(hub))),
        "aria2.shutdown" | "aria2.forceShutdown" => {
            let hub = hub.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                crate::shutdown(&hub).await;
            });
            Ok(json!("OK"))
        }
        // ---- HyperDownload's own
        "hd.peers" | "hd.trackers" | "hd.torrentMeta" => {
            let id = torrent_id_of(hub, param_gid(params, 0)?)?;
            match method {
                "hd.peers" => Ok(json!(hub.torrent.peers(id).map_err(|_| bad("Torrent unavailable."))?)),
                "hd.trackers" => Ok(json!(hub.torrent.trackers(id).map_err(|_| bad("Torrent unavailable."))?)),
                _ => Ok(json!({
                    "trackers": hub.torrent.trackers(id).map_err(|_| bad("Torrent unavailable."))?,
                    "isPrivate": hub.torrent.is_private(id),
                    "dhtEnabled": hub.torrent.dht_enabled(),
                })),
            }
        }
        "hd.reannounce" => {
            let id = torrent_id_of(hub, param_gid(params, 0)?)?;
            hub.torrent.reannounce(id).map_err(|e| bad(e.to_string()))?;
            Ok(json!("OK"))
        }
        "hd.addTrackers" => {
            let id = torrent_id_of(hub, param_gid(params, 0)?)?;
            let urls: Vec<String> = params
                .get(1)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .ok_or_else(|| bad("expected an array of tracker URLs"))?;
            let added = hub.torrent.add_trackers(id, &urls).await.map_err(|e| bad(e.to_string()))?;
            Ok(json!({ "added": added }))
        }
        "hd.state" => {
            let (disk, players) = tokio::join!(hub.download_disk(), tokio::task::spawn_blocking(crate::players::players));
            let options = hub.options.export(global_options(hub.seeding.defaults(), &hub.downloads));
            let mut snapshot = state(downloads(hub, true), options, disk);
            snapshot["version"] = json!(env!("CARGO_PKG_VERSION"));
            snapshot["players"] = json!(players.unwrap_or_default());
            Ok(snapshot)
        }
        "hd.list" => {
            let expand: std::collections::HashSet<String> = params
                .first()
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let mut out: Vec<Value> = hub
                .http_jobs()
                .into_iter()
                .map(|j| http_row(hub, j))
                .filter(|v| matches!(v["status"].as_str(), Some("active" | "paused" | "waiting")))
                .collect();
            let mut ids: Vec<usize> = hub.torrent.session.with_torrents(|it| it.map(|(id, _)| id).collect());
            ids.sort_by(|a, b| b.cmp(a));
            for id in ids {
                let gid_s = gid_text(TORRENT | id as u64);
                let Some(view) = hub.torrent.view(id, expand.contains(&gid_s)) else { continue };
                let v = torrent_status(hub, &view, true);
                if matches!(v["status"].as_str(), Some("active" | "paused" | "waiting")) || v["hdSeedPaused"].as_bool() == Some(true) {
                    out.push(v);
                }
            }
            for p in hub.torrent.pending() {
                let v = adding_status(&p);
                if matches!(v["status"].as_str(), Some("active" | "paused" | "waiting")) {
                    out.push(v);
                }
            }
            hub.mark_waiting(&mut out);
            Ok(Value::Array(out))
        }
        "hd.matchPaths" => {
            fn norm_path_key(s: &str) -> String {
                s.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
            }
            fn path_overlaps(a: &str, b: &str) -> bool {
                !a.is_empty()
                    && !b.is_empty()
                    && (a == b
                        || a.strip_prefix(b).is_some_and(|r| r.starts_with('\\'))
                        || b.strip_prefix(a).is_some_and(|r| r.starts_with('\\')))
            }
            let raw_paths: Vec<String> = params
                .first()
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            if raw_paths.is_empty() {
                return Ok(Value::Array(Vec::new()));
            }
            let del_keys: Vec<String> = raw_paths.iter().map(|s| norm_path_key(s)).filter(|k| !k.is_empty()).collect();
            let hdpart_targets: std::collections::HashMap<String, String> = raw_paths
                .iter()
                .filter(|s| s.to_ascii_lowercase().ends_with(".hdpart"))
                .map(|s| {
                    let stripped = &s[..s.len() - ".hdpart".len()];
                    let name = Path::new(stripped).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    (norm_path_key(stripped), name)
                })
                .collect();
            let mut out: Vec<Value> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for j in hub.http_jobs() {
                if matches!(j.download.status().phase, Phase::Done(_) | Phase::Failed(_) | Phase::Cancelled) {
                    continue;
                }
                let Some(target) = j.download.target() else { continue };
                let target_s = target.to_string_lossy();
                let stripped = target_s
                    .strip_suffix(".hdpart")
                    .or_else(|| target_s.strip_suffix(".HDPART"))
                    .unwrap_or(&target_s);
                let key = norm_path_key(stripped);
                let fallback_name = hdpart_targets.get(&key).map(String::as_str);
                let overlaps_parent = fallback_name.is_none() && del_keys.iter().any(|dk| path_overlaps(dk, &key));
                if fallback_name.is_some() || overlaps_parent {
                    let gid_s = gid_text(j.gid);
                    if seen.insert(gid_s.clone()) {
                        let name = target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| fallback_name.filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| gid_s.clone()));
                        out.push(json!({ "gid": gid_s, "name": name, "seeding": false }));
                    }
                }
            }
            let ids: Vec<usize> = hub.torrent.session.with_torrents(|it| it.map(|(id, _)| id).collect());
            for id in ids {
                let Some(view) = hub.torrent.view(id, false) else { continue };
                if view.state == "error" {
                    continue;
                }
                let out_key = norm_path_key(&view.output_folder);
                if !del_keys.iter().any(|dk| path_overlaps(dk, &out_key)) {
                    continue;
                }
                let paths = hub.torrent.selected_file_paths(id);
                let hit = if paths.is_empty() {
                    !view.name.is_empty() && {
                        let fk = norm_path_key(&Path::new(&view.output_folder).join(&view.name).to_string_lossy());
                        del_keys.iter().any(|dk| path_overlaps(dk, &fk))
                    }
                } else {
                    paths.iter().any(|p| {
                        let fk = norm_path_key(&p.to_string_lossy());
                        del_keys.iter().any(|dk| path_overlaps(dk, &fk))
                    })
                };
                if hit {
                    let gid_s = gid_text(TORRENT | id as u64);
                    if seen.insert(gid_s.clone()) {
                        let seeding = hub.seeding.is_seeding(&view) || (view.finished && view.state == "paused");
                        out.push(json!({ "gid": gid_s, "name": view.display_title, "seeding": seeding }));
                    }
                }
            }
            Ok(Value::Array(out))
        }
        "hd.popupStatus" => {
            let mut items: Vec<Value> = Vec::new();
            let mut speed = 0u64;
            let mut active_count = 0usize;
            let mut running_count = 0usize;
            let mut paused_count = 0usize;
            for j in hub.http_jobs() {
                let s = j.download.status();
                let st = match &s.phase {
                    Phase::Starting | Phase::Running => "active",
                    Phase::Paused => "paused",
                    Phase::Failed(_) => "error",
                    Phase::Done(_) | Phase::Cancelled => continue,
                };
                if st == "active" {
                    active_count += 1;
                    running_count += 1;
                    speed = speed.saturating_add(s.speed);
                } else if st == "paused" {
                    paused_count += 1;
                }
                let target = j.download.target();
                let name: String = s
                    .name
                    .clone()
                    .or_else(|| target.as_ref().and_then(|t| t.file_name()).map(|n| n.to_string_lossy().into_owned()))
                    .or_else(|| j.download.url().rsplit(['/', '\\']).next().map(str::to_string))
                    .unwrap_or_else(|| "download".into())
                    .chars()
                    .take(180)
                    .collect();
                let total = s.total.unwrap_or(0);
                let eta = (s.speed > 0 && total > s.done).then(|| (total - s.done) / s.speed);
                let err_txt: String = if let Phase::Failed(e) = &s.phase { e.chars().take(240).collect() } else { String::new() };
                items.push(json!({
                    "gid": gid_text(j.gid),
                    "name": name,
                    "status": st,
                    "done": s.done,
                    "total": total,
                    "speed": s.speed,
                    "eta": eta,
                    "error": err_txt,
                    "ended": false,
                }));
            }
            for e in hub.ended() {
                let Phase::Failed(ref err) = e.phase else { continue };
                let name: String = e.target.as_ref().and_then(|t| t.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into()).chars().take(180).collect();
                items.push(json!({
                    "gid": gid_text(e.gid),
                    "name": name,
                    "status": "error",
                    "done": 0,
                    "total": 0,
                    "speed": 0,
                    "eta": Value::Null,
                    "error": err.chars().take(240).collect::<String>(),
                    "ended": true,
                }));
            }
            for t in hub.torrent.list() {
                if hub.seeding.is_seeding(&t) || (t.finished && t.state == "paused") {
                    continue;
                }
                let st = match (t.state, t.finished) {
                    ("error", _) => "error",
                    ("paused", false) => "paused",
                    (_, false) => "active",
                    _ => continue,
                };
                let sp = (t.down * 1024.0 * 1024.0) as u64;
                if st == "active" {
                    active_count += 1;
                    running_count += 1;
                    speed = speed.saturating_add(sp);
                } else if st == "paused" {
                    paused_count += 1;
                }
                let name: String = if !t.display_title.is_empty() { t.display_title } else { t.name }.chars().take(180).collect();
                items.push(json!({
                    "gid": gid_text(TORRENT | t.id as u64),
                    "name": name,
                    "status": st,
                    "done": t.progress_bytes,
                    "total": t.total_bytes,
                    "speed": sp,
                    "eta": t.eta,
                    "error": t.error.unwrap_or_default().chars().take(240).collect::<String>(),
                    "ended": false,
                }));
            }
            for p in hub.torrent.pending() {
                let st = if p.error.is_some() { "error" } else { "waiting" };
                items.push(json!({
                    "gid": gid_text(ADDING | p.key),
                    "name": p.name.chars().take(180).collect::<String>(),
                    "status": st,
                    "done": 0,
                    "total": 0,
                    "speed": 0,
                    "eta": Value::Null,
                    "error": p.error.clone().unwrap_or_default().chars().take(240).collect::<String>(),
                    "ended": p.error.is_some(),
                }));
            }
            let total_items = items.len();
            items.truncate(8);
            Ok(json!({
                "ok": true,
                "running": true,
                "version": env!("CARGO_PKG_VERSION"),
                "active": active_count,
                "runningCount": running_count,
                "pausedCount": paused_count,
                "totalItems": total_items,
                "speed": speed,
                "turtle": turtle_json(hub),
                "items": items,
            }))
        }
        "hd.disk" => {
            let dir = PathBuf::from(params.first().and_then(Value::as_str).ok_or_else(|| bad("Choose a folder."))?);
            Ok(tokio::task::spawn_blocking(move || {
                let existing = dir.ancestors().find(|p| p.is_dir()).unwrap_or(&dir);
                hd_torrent::engine::Engine::disk_for(existing)
            })
            .await
            .unwrap_or_default())
        }
        "hd.previewStatus" | "hd.discardPreview" | "hd.claimChoice" => {
            let Named::Adding(key) = hub::named(param_gid(params, 0)?) else {
                return Err(bad("Expected a pending torrent."));
            };
            if method == "hd.discardPreview" {
                hub.torrent.discard_preview(key);
                return Ok(json!("OK"));
            }
            if method == "hd.claimChoice" {
                let owner = params.get(1).and_then(Value::as_str).unwrap_or_default();
                return Ok(json!(hub.torrent.claim_choice(key, owner, params.get(2) == Some(&Value::Bool(true)))));
            }
            let p = hub.torrent.preview(key).ok_or_else(|| bad("The preview has expired. Try again."))?;
            if p.error.is_some() {
                return Err(bad("Could not read the torrent. Check the file or link."));
            }
            if params.get(1).and_then(Value::as_bool) == Some(true) {
                return Ok(Value::Null);
            }
            Ok(choice(&p))
        }
        "hd.choices" => Ok(Value::Array(
            hub.torrent
                .pending()
                .into_iter()
                .filter(|p| p.choice.is_some() && !p.claimed())
                .map(|p| choice(&p))
                .collect(),
        )),
        "hd.choose" | "hd.acceptPreview" => {
            let gid = param_gid(params, 0)?;
            let Named::Adding(key) = hub::named(gid) else {
                return Err(bad("not a torrent waiting for a choice"));
            };
            let files: Vec<usize> = params
                .get(1)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or(v.as_u64().map(|n| n as usize)))
                        .filter(|n| *n > 0)
                        .map(|n| n - 1)
                        .collect()
                })
                .unwrap_or_default();
            let preview = method == "hd.acceptPreview";
            if !preview {
                let maybe_dir = params.get(2).and_then(Value::as_str).filter(|s| !s.trim().is_empty() && Path::new(s.trim()).is_absolute());
                let chosen_dir = match maybe_dir {
                    Some(d) => {
                        let p = validate_dir(d)?;
                        let _ = hub::ensure_dir(&p);
                        Some(p)
                    }
                    None => None,
                };
                if let Some(ref target_dir) = chosen_dir
                    && let Some(pending) = hub.torrent.pending().into_iter().find(|p| p.key == key)
                    && let Some(ch) = pending.choice
                {
                    let selected_set: std::collections::HashSet<usize> = files.iter().copied().collect();
                    let target_check = target_dir.clone();
                    let space_err = tokio::task::spawn_blocking(move || {
                        let mut needed: u64 = 0;
                        for f in &ch.files {
                            if !selected_set.contains(&f.idx) {
                                continue;
                            }
                            let existing = std::fs::metadata(target_check.join(&f.name)).map(|m| m.len()).unwrap_or(0);
                            needed = needed.saturating_add(f.len.saturating_sub(existing));
                        }
                        if needed > 0
                            && let Some(free) = hub::free_disk_space(&target_check)
                            && needed > free
                        {
                            return Some((needed, free));
                        }
                        None
                    })
                    .await
                    .unwrap_or(None);
                    if let Some((needed, free)) = space_err {
                        return Err(bad(format!(
                            "Not enough disk space on {}: need {}, {} available",
                            target_dir.display(),
                            hub::fmt_bytes(needed),
                            hub::fmt_bytes(free)
                        )));
                    }
                }
                hub.torrent.choose_in(key, files, chosen_dir).map_err(|e| bad(e.to_string()))?;
                return Ok(json!("OK"));
            }
            let opts = params.get(2).unwrap_or(&empty);
            let ask = opts.get("hd-ask-files").map_or_else(|| hub.torrent.settings().ask_files, |_| flag(opts, "hd-ask-files"));
            let options = Some(AddOptions { ask, preview: false, use_suggested: !ask, ..destination(hub, opts) });
            let owner = params.get(2).and_then(Value::as_str).unwrap_or_default();
            let later = params.get(1).is_some_and(Value::is_null);
            let rate = crate::options::job_rate(opts).map_err(bad)?;
            hub.torrent.accept(key, (!later).then_some(files), options, owner).map_err(|e| bad(e.to_string()))?;
            hub.note_addition(key, force_on_add(opts), rate, flag(opts, "hd-from-sheet"));
            Ok(json!("OK"))
        }
        "hd.probe" => {
            let gid = param_gid(params, 0)?;
            let Named::Http(g) = hub::named(gid) else {
                return status_of(hub, gid).ok_or_else(|| bad("no such download"));
            };
            let d = hub.http(g).ok_or_else(|| bad("no such download"))?;
            let _ = tokio::task::spawn_blocking(move || d.probe_metadata()).await;
            status_of(hub, gid).ok_or_else(|| bad("no such download"))
        }
        "hd.streamUrl" => {
            let gid = param_gid(params, 0)?;
            let file = params
                .get(1)
                .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or(v.as_u64().map(|n| n as usize)))
                .filter(|n| *n > 0)
                .ok_or_else(|| bad("a file index (from 1) is needed"))?;
            let Named::Torrent(id) = hub::named(gid) else {
                return Err(bad("only a torrent's files stream"));
            };
            let fidx = file - 1;
            let tok = hub.scoped_stream_token(id, fidx);
            Ok(json!(format!("{}?token={tok}", hub.torrent.stream_url(id, fidx))))
        }
        "hd.setFilePriorities" => {
            let gid = param_gid(params, 0)?;
            let arr = params.get(1).and_then(Value::as_array).ok_or_else(|| bad("a list of [fileIndex, priority] pairs is needed"))?;
            let mut updates: Vec<(usize, u8)> = Vec::with_capacity(arr.len());
            for item in arr {
                let pair = item.as_array().ok_or_else(|| bad("each entry must be [fileIndex, priority]"))?;
                let file = pair
                    .first()
                    .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or(v.as_u64().map(|n| n as usize)))
                    .filter(|n| *n > 0)
                    .ok_or_else(|| bad("a file index (from 1) is needed"))?;
                let prio = pair
                    .get(1)
                    .and_then(|v| v.as_str().and_then(|s| s.parse::<u8>().ok()).or(v.as_u64().map(|n| n as u8)))
                    .filter(|&p| p <= 2)
                    .ok_or_else(|| bad("priority must be 0 (skip), 1 (normal) or 2 (high)"))?;
                updates.push((file - 1, prio));
            }
            let id = torrent_id_of(hub, gid)?;
            let any_prio = updates.iter().any(|&(_, p)| p > 0);
            hub.torrent.set_file_priorities(id, &updates).await.map_err(|e| bad(e.to_string()))?;
            if any_prio
                && let Some(hash) = torrent_hash(hub, gid)
            {
                hub.seeding.resume(&hash);
            }
            Ok(json!("OK"))
        }
        "hd.setFilePriority" => {
            let gid = param_gid(params, 0)?;
            let file = params
                .get(1)
                .and_then(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or(v.as_u64().map(|n| n as usize)))
                .filter(|n| *n > 0)
                .ok_or_else(|| bad("a file index (from 1) is needed"))?;
            let prio = params
                .get(2)
                .and_then(|v| v.as_str().and_then(|s| s.parse::<u8>().ok()).or(v.as_u64().map(|n| n as u8)))
                .filter(|&p| p <= 2)
                .ok_or_else(|| bad("priority must be 0 (skip), 1 (normal) or 2 (high)"))?;
            let id = torrent_id_of(hub, gid)?;
            hub.torrent.set_file_priority(id, file - 1, prio).await.map_err(|e| bad(e.to_string()))?;
            if prio > 0
                && let Some(hash) = torrent_hash(hub, gid)
            {
                hub.seeding.resume(&hash);
            }
            Ok(json!("OK"))
        }
        "hd.setFiles" => {
            let gid = param_gid(params, 0)?;
            let files: Vec<usize> = params
                .get(1)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().and_then(|s| s.parse::<usize>().ok()).or(v.as_u64().map(|n| n as usize))).filter(|n| *n > 0).map(|n| n - 1).collect())
                .unwrap_or_default();
            let id = torrent_id_of(hub, gid)?;
            hub.torrent.select_files(id, &files, true).await.map_err(|e| bad(e.to_string()))?;
            let _ = hub.torrent.apply_priorities(id).await;
            if let Some(hash) = torrent_hash(hub, gid) {
                hub.seeding.resume(&hash);
            }
            Ok(json!("OK"))
        }
        "hd.setSequential" => {
            let gid = param_gid(params, 0)?;
            let on = params.get(1).and_then(Value::as_bool).ok_or_else(|| bad("boolean sequential flag is required"))?;
            let id = torrent_id_of(hub, gid)?;
            hub.torrent.set_sequential(id, on).await.map_err(|e| bad(e.to_string()))?;
            Ok(json!({ "sequential": on }))
        }
        "hd.setUrl" => {
            let gid = param_gid(params, 0)?;
            let url = params.get(1).and_then(Value::as_str).map(str::trim).filter(|u| is_http_url(u)).ok_or_else(|| bad("an http or https URL is needed"))?;
            #[cfg(not(test))]
            if is_blocked_url(url) {
                return Err(bad("local or loopback URLs are not allowed"));
            }
            let Named::Http(g) = hub::named(gid) else {
                return Err(bad("only HTTP downloads support replacing the URL"));
            };
            if hub.set_http_url(g, url.to_string()) {
                Ok(json!("OK"))
            } else {
                Err(bad("pause or stop the download before changing its URL"))
            }
        }
        "hd.getTurtle" => Ok(turtle_json(hub)),
        "hd.setTurtle" => {
            let obj = params.first().ok_or_else(|| bad("turtle config object is required"))?;
            let mut changes = serde_json::Map::new();
            if let Some(on) = obj.get("enabled").and_then(Value::as_bool) {
                changes.insert("hd-slow-mode".into(), json!(on));
            }
            for (src, dst) in [
                ("downloadLimit", "hd-alt-download-limit"),
                ("uploadLimit", "hd-alt-upload-limit"),
                ("scheduleStart", "hd-slow-schedule-start"),
                ("scheduleEnd", "hd-slow-schedule-end"),
                ("scheduleDays", "hd-slow-schedule-days"),
            ] {
                if let Some(v) = obj.get(src)
                    && !v.is_null()
                {
                    changes.insert(dst.into(), v.clone());
                }
            }
            if let Some(on) = obj.get("scheduleEnabled").and_then(Value::as_bool) {
                changes.insert("hd-slow-schedule-enabled".into(), json!(on));
            }
            if !changes.is_empty() {
                hub.options.change(&hub.data, &Value::Object(changes)).map_err(bad)?;
            }
            Ok(turtle_json(hub))
        }
        "hd.getProxy" => {
            let cfg = hub.proxy();
            let mode = match cfg.mode {
                hd_engine::ProxyMode::System => "system",
                hd_engine::ProxyMode::Manual => "manual",
                hd_engine::ProxyMode::Direct => "direct",
            };
            Ok(json!({
                "mode": mode,
                "url": hd_engine::proxy::redact_proxy_url(&cfg.url),
                "username": cfg.username.unwrap_or_default(),
                "hasPassword": cfg.password.as_deref().is_some_and(|s| !s.is_empty()),
                "bypass": cfg.bypass,
            }))
        }
        "hd.setProxy" => {
            let obj = params.first().ok_or_else(|| bad("proxy config object is required"))?;
            let mode = match opt_str(obj, "mode").as_deref() {
                Some("manual") => hd_engine::ProxyMode::Manual,
                Some("direct") => hd_engine::ProxyMode::Direct,
                Some("system") | None => hd_engine::ProxyMode::System,
                Some(m) => return Err(bad(format!("unknown proxy mode: {m}"))),
            };
            let raw_url = opt_str(obj, "url").unwrap_or_default().trim().to_string();
            let (url, inline_user, inline_pass) = hd_engine::proxy::split_url_credentials(&raw_url);
            let username = opt_str(obj, "username").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).or(inline_user);
            let bypass = opt_str(obj, "bypass").unwrap_or_default().trim().to_string();
            let keep_password = obj.get("keepPassword").and_then(Value::as_bool).unwrap_or(false);
            let password = if keep_password {
                inline_pass.or_else(|| hub.proxy().password)
            } else {
                opt_str(obj, "password").filter(|s| !s.is_empty()).or(inline_pass)
            };
            if mode == hd_engine::ProxyMode::Manual {
                hd_engine::proxy::build_proxy_url(&url, username.as_deref(), password.as_deref()).map_err(bad)?;
            }
            hub.set_proxy(hd_engine::ProxyConfig { mode, url, username, password, bypass }).map_err(bad)?;
            Ok(json!("OK"))
        }
        "hd.testProxy" => {
            let obj = params.first().unwrap_or(&empty);
            let cfg = if obj.get("mode").is_some() {
                let mode = match opt_str(obj, "mode").as_deref() {
                    Some("manual") => hd_engine::ProxyMode::Manual,
                    Some("direct") => hd_engine::ProxyMode::Direct,
                    _ => hd_engine::ProxyMode::System,
                };
                let url = opt_str(obj, "url").unwrap_or_default().trim().to_string();
                let username = opt_str(obj, "username").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let bypass = opt_str(obj, "bypass").unwrap_or_default().trim().to_string();
                let keep_password = obj.get("keepPassword").and_then(Value::as_bool).unwrap_or(false);
                let password = if keep_password { hub.proxy().password } else { opt_str(obj, "password").filter(|s| !s.is_empty()) };
                hd_engine::ProxyConfig { mode, url, username, password, bypass }
            } else {
                hub.proxy()
            };
            let test_url = opt_str(obj, "testUrl").unwrap_or_else(|| "https://example.com".to_string());
            let res = tokio::task::spawn_blocking(move || hd_engine::test_proxy(&cfg, &test_url)).await.map_err(|e| bad(e.to_string()))?;
            match res {
                Ok((status, elapsed_ms, effective)) => Ok(json!({ "ok": true, "status": status, "elapsedMs": elapsed_ms, "effectiveProxy": effective })),
                Err(err) => Ok(json!({ "ok": false, "error": err })),
            }
        }
        _ => Err((1, format!("No such method: {method}"))),
    }
}

fn torrent_hash(hub: &Hub, gid: u64) -> Option<String> {
    let id = match hub::named(gid) {
        Named::Torrent(id) => id,
        Named::Adding(key) => hub.torrent.resolved(key)?,
        Named::Http(_) => return None,
    };
    hub.torrent.view(id, false).map(|t| t.info_hash)
}

fn seed_options(l: Limits) -> Value {
    let ratio = if l.ratio.fract() == 0.0 { format!("{:.1}", l.ratio) } else { l.ratio.to_string() };
    let mut o = json!({ "seed-ratio": ratio });
    if let Some(m) = l.time_minutes {
        o["seed-time"] = json!(m.to_string());
    }
    o
}

fn global_options(limits: Limits, dir: &std::path::Path) -> Value {
    let mut options = seed_options(limits);
    options["dir"] = json!(dir.display().to_string());
    options["max-overall-download-limit"] = json!("0");
    options["max-overall-upload-limit"] = json!("0");
    options["max-concurrent-downloads"] = json!("0");
    options
}

fn global_stat(list: &[Value]) -> Value {
    let (mut down, mut up) = (0u64, 0u64);
    let (mut active, mut waiting, mut stopped) = (0, 0, 0);
    for row in list {
        let speed = |key: &str| row[key].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        down += speed("downloadSpeed");
        up += speed("uploadSpeed");
        match row["status"].as_str() {
            Some("active") => active += 1,
            Some("paused" | "waiting") => waiting += 1,
            Some("complete" | "error" | "removed") => stopped += 1,
            _ => {}
        }
    }
    json!({
        "downloadSpeed": down.to_string(),
        "uploadSpeed": up.to_string(),
        "numActive": active.to_string(),
        "numWaiting": waiting.to_string(),
        "numStopped": stopped.to_string(),
        "numStoppedTotal": stopped.to_string(),
    })
}

fn state(downloads: Vec<Value>, options: Value, disk: Value) -> Value {
    let mut result = json!({ "stat": global_stat(&downloads), "options": options, "disk": disk });
    result["downloads"] = Value::Array(downloads);
    result
}

fn window(list: Vec<Value>, params: &[Value]) -> Value {
    let offset = params.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
    let num = params.get(1).and_then(Value::as_u64).unwrap_or(1000) as usize;
    Value::Array(list.into_iter().skip(offset).take(num).collect())
}

fn all(hub: &Hub) -> Vec<Value> {
    downloads(hub, false)
}

#[cfg(windows)]
#[allow(dead_code)]
pub async fn pause_all(hub: &Arc<Hub>, pause: bool) {
    let _guard = hub.admission.lock().await;
    hub.resolve_additions();
    for row in all(hub) {
        let method = if pause && ((row["status"] == "active" && row["hdSeeding"] != true) || row["hdQueuePosition"].is_number()) {
            "aria2.pause"
        } else if !pause && row["status"] == "paused" {
            "aria2.unpause"
        } else {
            continue;
        };
        if let Err((_, e)) = call_method(hub, method, &[row["gid"].clone()]).await {
            eprintln!("{e}");
        }
    }
    hub.advance().await;
}

fn downloads(hub: &Hub, maps: bool) -> Vec<Value> {
    let mut out: Vec<Value> = hub.http_jobs().into_iter().map(|j| http_row(hub, j)).collect();
    for e in hub.ended() {
        let s = hd_engine::Status {
            phase: e.phase.clone(),
            name: e.target.as_ref().and_then(|t| t.file_name()).map(|n| n.to_string_lossy().into_owned()),
            total: None,
            done: 0,
            speed: 0,
            connections: 0,
            resumable: false,
            reconnecting: false,
            retry_in: None,
            retries: 0,
            last_error: None,
            awaiting_dir: false,
            segments: Vec::new(),
        };
        let mut row = http_status(e.gid, &s, &e.url, &e.dir, e.target.clone());
        row["hdEnded"] = json!(true);
        out.push(row);
    }
    for t in hub.torrent.list() {
        out.push(torrent_status(hub, &t, maps));
    }
    for p in hub.torrent.pending() {
        out.push(adding_status(&p));
    }
    hub.mark_waiting(&mut out);
    out
}

#[cfg(windows)]
#[allow(dead_code)]
pub fn notice_row(hub: &Hub, gid: u64) -> Option<Value> {
    match hub::named(gid) {
        Named::Torrent(id) => hub.torrent.view(id, true).map(|t| torrent_status(hub, &t, false)),
        _ => status_of(hub, gid),
    }
}

fn status_of(hub: &Hub, gid: u64) -> Option<Value> {
    let mut row = match hub::named(gid) {
        Named::Http(g) => match hub.http_job(g) {
            Some(job) => Some(http_row(hub, job)),
            None => all(hub).into_iter().find(|s| s["gid"] == gid_text(g)),
        },
        Named::Torrent(id) => hub.torrent.view(id, true).map(|t| torrent_status(hub, &t, true)),
        Named::Adding(key) => match hub.torrent.resolved(key) {
            Some(id) => hub.torrent.view(id, true).map(|t| torrent_status(hub, &t, true)),
            None => hub.torrent.pending().into_iter().find(|p| p.key == key).map(|p| adding_status(&p)),
        },
    }?;
    hub.mark_waiting(std::slice::from_mut(&mut row));
    Some(row)
}

fn http_row(hub: &Hub, job: hub::HttpJob) -> Value {
    let d = job.download;
    let mut row = http_status(job.gid, &d.status(), &d.url(), &job.dir, d.target());
    row["hdDownloadLimit"] = json!(d.limit());
    row["hdForced"] = json!(hub.is_forced(job.gid));
    row["hdAdded"] = json!(job.added);
    row["hdFinished"] = json!(d.finished().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()));
    if hub.was_resumed(job.gid) {
        row["hdResumed"] = json!(true);
    }
    if let Some(r) = job.referer.filter(|s| !s.is_empty()) {
        row["hdReferer"] = json!(r);
    }
    if let Some(f) = job.fallback_url.filter(|s| !s.is_empty()) {
        row["hdFallbackUri"] = json!(f);
    }
    if row["status"] == "complete"
        && let Some(hash) = d.verified_sha256()
    {
        row["hdSha256"] = json!(hash);
    }
    row
}

fn http_status(gid: u64, s: &hd_engine::Status, url: &str, dir: &std::path::Path, target: Option<PathBuf>) -> Value {
    let status = match &s.phase {
        Phase::Starting | Phase::Running => "active",
        Phase::Paused => "paused",
        Phase::Done(_) => "complete",
        Phase::Failed(_) => "error",
        Phase::Cancelled => "removed",
    };
    let error = if let Phase::Failed(e) = &s.phase { Some(e.clone()) } else { None };
    let total = s.total.unwrap_or(if matches!(s.phase, Phase::Done(_)) { s.done } else { 0 });
    let path = target.map(|t| t.display().to_string()).unwrap_or_default();
    json!({
        "gid": gid_text(gid),
        "status": status,
        "totalLength": total.to_string(),
        "completedLength": s.done.to_string(),
        "uploadLength": "0",
        "downloadSpeed": s.speed.to_string(),
        "uploadSpeed": "0",
        "connections": s.connections.to_string(),
        "dir": dir.display().to_string(),
        "errorCode": if error.is_some() { "1" } else { "0" },
        "errorMessage": error.unwrap_or_default(),
        "files": [{ "index": "1", "path": path, "length": total.to_string(), "completedLength": s.done.to_string(), "selected": "true", "uris": [{ "uri": url, "status": "used" }] }],
        "hdKind": "http",
        "hdResumable": s.resumable,
        "hdAwaitingDir": s.awaiting_dir,
        "hdReconnecting": s.reconnecting,
        "hdRetryIn": s.retry_in,
        "hdRetries": s.retries,
        "hdLastError": s.last_error,
        "hdSegments": segments_json(&s.segments),
    })
}

fn segments_json(segs: &[hd_engine::Segment]) -> Value {
    let mut v: Vec<hd_engine::Segment> = segs.to_vec();
    while v.len() > MAX_SEGMENTS {
        let i = (0..v.len() - 1).min_by_key(|&i| v[i + 1].end - v[i].start).unwrap_or(0);
        let (a, b) = (v[i], v[i + 1]);
        v[i] = hd_engine::Segment { start: a.start, end: b.end, done: a.done + b.done, active: a.active || b.active };
        v.remove(i + 1);
    }
    Value::Array(v.iter().map(|s| json!([s.start, s.end, s.done, s.active])).collect())
}

const MAX_SEGMENTS: usize = 64;

#[cfg(test)]
pub fn piece_map(have: &[bool], buckets: usize) -> String {
    if have.is_empty() || buckets == 0 {
        return String::new();
    }
    let n = have.len();
    (0..buckets.min(n))
        .map(|b| {
            let (from, to) = (b * n / buckets.min(n), ((b + 1) * n / buckets.min(n)).max(b * n / buckets.min(n) + 1));
            let got = have[from..to].iter().filter(|h| **h).count();
            char::from(b'0' + (got * 9 / (to - from)) as u8)
        })
        .collect()
}

fn torrent_status(hub: &Hub, t: &TorrentView, map: bool) -> Value {
    let seeding = hub.seeding.is_seeding(t);
    let limits = hub.seeding.limits(&t.info_hash);
    let seq = hub.torrent.is_sequential(&t.info_hash);
    let gid = TORRENT | t.id as u64;
    let mut row = torrent_row(t, seeding, limits, None);
    row["hdDownloadLimit"] = json!(hub.limit(gid));
    row["hdForced"] = json!(hub.is_forced(gid));
    row["hdSequential"] = json!(seq);
    if t.finished && t.state == "paused" {
        row["hdSeedPaused"] = json!(true);
    }
    if map
        && let Some(m) = hub.torrent.piece_map_string(t.id, 120)
    {
        row["hdMap"] = json!(m);
    }
    row
}

fn torrent_row(t: &TorrentView, seeding: bool, limits: Limits, have: Option<&[bool]>) -> Value {
    let status = match (t.state, t.finished) {
        ("error", _) => "error",
        _ if seeding => "active",
        ("paused", true) => "complete",
        ("paused", false) => "paused",
        (_, true) => "complete",
        _ => "active",
    };
    let files: Vec<Value> = t
        .files
        .as_ref()
        .map(|fs| {
            fs.iter()
                .map(|f| {
                    json!({
                        "index": (f.idx + 1).to_string(),
                        "path": f.path,
                        "kind": f.kind,
                        "length": f.len.to_string(),
                        "completedLength": f.progress.to_string(),
                        "selected": f.included.to_string(),
                        "hdPriority": f.priority,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut row = json!({
        "gid": gid_text(TORRENT | t.id as u64),
        "status": status,
        "totalLength": t.total_bytes.to_string(),
        "completedLength": t.progress_bytes.to_string(),
        "uploadLength": t.uploaded.to_string(),
        "seeder": seeding.to_string(),
        "hdSeeding": seeding,
        "hdSeedRatio": format!("{:.1}", limits.ratio),
        "hdSeedTime": limits.time_minutes.map(|m| m.to_string()),
        "downloadSpeed": ((t.down * 1024.0 * 1024.0) as u64).to_string(),
        "uploadSpeed": ((t.up * 1024.0 * 1024.0) as u64).to_string(),
        "connections": t.peers.to_string(),
        "hdSeenPeers": t.seen_peers,
        "hdAdded": t.added_at,
        "hdFinished": t.finished_at,
        "numSeeders": "0",
        "infoHash": t.info_hash,
        "dir": t.output_folder,
        "errorCode": if t.error.is_some() { "1" } else { "0" },
        "errorMessage": t.error.clone().unwrap_or_default(),
        "bittorrent": { "info": { "name": t.name } },
        "files": files,
        "hdKind": "torrent",
        "hdTitle": t.display_title,
        "hdMainFile": t.main_file.map(|i| (i + 1).to_string()),
        "hdEta": t.eta,
    });
    if let Some(files) = &t.files {
        let names = files.iter().map(|f| (f.path.clone(), f.len)).collect::<Vec<_>>();
        let suggested = hd_torrent::media::pick_files(&names).unwrap_or_else(|| (0..files.len()).collect());
        row["suggested"] = json!(suggested.iter().map(|i| (i + 1).to_string()).collect::<Vec<_>>());
    }
    #[cfg(test)]
    if let Some(have) = have {
        row["hdMap"] = json!(piece_map(have, 120));
    }
    let _ = have;
    row
}

fn adding_status(p: &hd_torrent::engine::Pending) -> Value {
    adding_row(p.key, &p.name, p.error.as_deref(), p.choice.is_some())
}

fn adding_row(key: u64, name: &str, error: Option<&str>, choosing: bool) -> Value {
    json!({
        "gid": gid_text(ADDING | key),
        "status": if error.is_some() { "error" } else { "waiting" },
        "totalLength": "0",
        "completedLength": "0",
        "downloadSpeed": "0",
        "uploadSpeed": "0",
        "connections": "0",
        "errorCode": if error.is_some() { "1" } else { "0" },
        "errorMessage": error.unwrap_or_default(),
        "bittorrent": { "info": { "name": name } },
        "files": [],
        "hdKind": "torrent",
        "hdChoice": choosing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_accepts_aria2_strings_and_json_booleans() {
        assert!(!force_on_add(&json!({})));
        assert!(!force_on_add(&json!({"hd-queue":true})));
        assert!(force_on_add(&json!({"hd-queue":false})));
        assert!(add_options(&json!({"pause":"true"})).paused);
        assert!(add_options(&json!({"pause":true})).paused);
        assert!(!add_options(&json!({"pause":"false"})).paused);
        assert!(!add_options(&json!({})).paused);
        for m in ["hd.setUrl", "hd.reannounce", "hd.addTrackers", "hd.torrentMeta", "hd.getTurtle", "hd.setTurtle", "hd.popupStatus", "aria2.forceStart"] {
            assert!(METHODS.contains(&m), "missing {m}");
        }
    }

    #[test]
    fn a_torrent_map_and_an_http_bar_stay_small() {
        let have: Vec<bool> = (0..10).map(|i| i < 5).collect();
        assert_eq!(piece_map(&have, 10), "9999900000");
        assert_eq!(piece_map(&have, 5), "99400");
        assert_eq!(piece_map(&have, 50), "9999900000");
        assert_eq!(piece_map(&[], 10), "");
        let segs: Vec<hd_engine::Segment> = (0..100).map(|i| hd_engine::Segment { start: i * 10, end: i * 10 + 10, done: 5, active: i == 3 }).collect();
        let v = segments_json(&segs);
        let a = v.as_array().unwrap();
        assert_eq!(a.len(), MAX_SEGMENTS);
        let written: u64 = a.iter().map(|s| s[2].as_u64().unwrap()).sum();
        assert_eq!(written, 500);
    }

    #[test]
    fn validate_dir_rejects_system_and_traversal_paths() {
        assert!(validate_dir(r"C:\Windows\System32").is_err());
        assert!(validate_dir(r"C:\Users\Adel\..\Windows").is_err());
        assert!(validate_dir(r"\\server\share\dir").is_err());
        assert!(validate_dir("relative/path").is_err());
        assert!(validate_dir(r"C:\Users\Adel\Downloads").is_ok());
    }
}
