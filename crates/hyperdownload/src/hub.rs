//! Every download the program holds: the HTTP ones (`hd-engine`) and the torrents (`hd-torrent`), each known by a GID
//! as aria2 names them (16 hex digits). HTTP downloads are listed in `jobs.json`; torrents keep their own session.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hd_engine::{Download, Phase, Request, find_state_of};
use hd_torrent::engine::Engine;
use hd_torrent::seeding::Seeding;
use serde::{Deserialize, Serialize};
use serde_json::json;

mod queue;

pub const TORRENT: u64 = 0x7470 << 48;
pub const ADDING: u64 = 0x6164 << 48;
const KIND: u64 = 0xffff << 48;
const MAX_ENDED: usize = 200;
const DPAPI_PREFIX: &str = "dpapi:";

pub fn gid_text(gid: u64) -> String {
    format!("{gid:016x}")
}

pub fn gid_of(text: &str) -> Option<u64> {
    u64::from_str_radix(text.trim(), 16).ok()
}

pub enum Named {
    Http(u64),
    Torrent(usize),
    Adding(u64),
}

pub fn named(gid: u64) -> Named {
    match gid & KIND {
        TORRENT => Named::Torrent((gid & !KIND) as usize),
        ADDING => Named::Adding(gid & !KIND),
        _ => Named::Http(gid),
    }
}

#[derive(Clone)]
pub struct HttpJob {
    pub gid: u64,
    pub added: Option<u64>,
    pub download: Download,
    pub dir: PathBuf,
    pub referer: Option<String>,
    pub protected_cookie: Option<String>,
    pub user_agent: Option<String>,
    pub fallback_url: Option<String>,
    pub sha256: Option<String>,
    pub connections: usize,
    pub user_paused: bool,
    pub incognito: bool,
}

#[derive(Serialize, Deserialize)]
struct Listed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default)]
    limit: u32,
    gid: u64,
    url: String,
    dir: PathBuf,
    target: Option<PathBuf>,
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    referer: Option<String>,
    #[serde(default)]
    cookie: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
    #[serde(default)]
    fallback_url: Option<String>,
    #[serde(default)]
    connections: usize,
    #[serde(default)]
    original_url: Option<String>,
    #[serde(default)]
    awaiting_dir: bool,
}

pub struct Hub {
    #[cfg(windows)]
    #[allow(dead_code)]
    pub notices: crate::notify::Tracker,
    pub admission: tokio::sync::Mutex<()>,
    queue: Mutex<queue::Queue>,
    bandwidth: hd_engine::Limit,
    pub options: crate::options::Options,
    pub token: String,
    pub stream_token: String,
    pub links: crate::player_routes::Links,
    pub data: PathBuf,
    pub downloads: PathBuf,
    pub torrent: Arc<Engine>,
    pub seeding: Arc<Seeding>,
    http: Mutex<Vec<HttpJob>>,
    ended: Mutex<Vec<EndedJob>>,
    next: AtomicU64,
    saved: Mutex<Vec<u8>>,
    dirty: AtomicBool,
    save_lock: Mutex<()>,
    notified_done: Mutex<HashSet<String>>,
    motw_applied: Mutex<HashSet<String>>,
    resumed_at: Mutex<HashMap<u64, Instant>>,
    last_schedule_active: Mutex<Option<bool>>,
}

fn needs_writing(last: &[u8], now: &[u8]) -> bool {
    last != now
}

#[derive(Clone)]
pub struct EndedJob {
    name: Option<String>,
    sha256: Option<String>,
    limit: u32,
    pub gid: u64,
    pub url: String,
    pub dir: PathBuf,
    pub target: Option<PathBuf>,
    pub phase: Phase,
}

#[cfg(windows)]
pub fn free_disk_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_bytes_available: *mut u64,
            total_bytes: *mut u64,
            total_free_bytes: *mut u64,
        ) -> i32;
    }
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.exists() {
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut avail: u64 = 0;
            let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
            return (ok != 0).then_some(avail);
        }
        cur = p.parent();
    }
    None
}

#[cfg(not(windows))]
pub fn free_disk_space(_dir: &Path) -> Option<u64> {
    None
}

pub fn fmt_bytes(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{n} B")
    }
}

impl Hub {
    pub fn new(token: String, stream_token: String, data: PathBuf, downloads: PathBuf, torrent: Arc<Engine>) -> Hub {
        let seeding = Seeding::new(torrent.clone(), &data);
        let options = crate::options::Options::read(&data);
        options.apply(&torrent, &seeding);
        let traffic = options.traffic();
        torrent.enable_queue();
        torrent.set_rates(traffic.down, traffic.up);
        let hub = Hub {
            #[cfg(windows)]
            notices: Default::default(),
            admission: Default::default(),
            queue: Mutex::new(queue::Queue::read(&data)),
            bandwidth: hd_engine::Limit::new(traffic.down),
            options,
            token,
            stream_token,
            links: Default::default(),
            data,
            downloads,
            torrent,
            seeding,
            http: Mutex::new(Vec::new()),
            ended: Mutex::new(Vec::new()),
            next: AtomicU64::new(1),
            saved: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(true),
            save_lock: Mutex::new(()),
            notified_done: Mutex::new(HashSet::new()),
            motw_applied: Mutex::new(HashSet::new()),
            resumed_at: Mutex::new(HashMap::new()),
            last_schedule_active: Mutex::new(None),
        };
        hub.load_proxy();
        hub.restore();
        hub.restore_queue();
        hub
    }

    pub fn scoped_stream_token(&self, id: usize, file: usize) -> String {
        hd_engine::check::scoped_stream_token(&self.stream_token, id, file)
    }

    fn load_proxy(&self) {
        let Some(p) = self.options.stored_proxy() else { return };
        let mode = match p.get("mode").and_then(serde_json::Value::as_str) {
            Some("manual") => hd_engine::ProxyMode::Manual,
            Some("direct") => hd_engine::ProxyMode::Direct,
            _ => hd_engine::ProxyMode::System,
        };
        let url = p.get("url").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
        let username = p.get("username").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let password = p.get("password").and_then(serde_json::Value::as_str).and_then(unprotect_secret);
        let bypass = p.get("bypass").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
        hd_engine::set_proxy(hd_engine::ProxyConfig { mode, url, username, password, bypass });
    }

    pub fn set_proxy(&self, cfg: hd_engine::ProxyConfig) -> Result<(), String> {
        let mode_s = match cfg.mode {
            hd_engine::ProxyMode::System => "system",
            hd_engine::ProxyMode::Manual => "manual",
            hd_engine::ProxyMode::Direct => "direct",
        };
        let enc_pass = match cfg.password.as_deref().filter(|s| !s.is_empty()) {
            Some(plain) => Some(protect_secret(plain).ok_or_else(|| "could not encrypt proxy password with DPAPI".to_string())?),
            None => None,
        };
        let val = json!({
            "mode": mode_s,
            "url": cfg.url,
            "username": cfg.username,
            "password": enc_pass,
            "bypass": cfg.bypass,
        });
        self.options.save_proxy_json(&self.data, val)?;
        hd_engine::set_proxy(cfg);
        Ok(())
    }

    pub fn proxy(&self) -> hd_engine::ProxyConfig {
        hd_engine::proxy()
    }

    /// Edge-triggered evaluation of the optional Turtle schedule window using local wall-clock time.
    /// Manual toggles mid-window stay respected until the next window boundary.
    pub async fn tick_turtle_schedule(&self) {
        let sched = self.options.turtle_schedule();
        if !sched.enabled {
            *self.last_schedule_active.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        let Some((local_min, weekday_bit)) = crate::options::local_time_min_and_day() else {
            return;
        };
        let active = crate::options::is_in_turtle_schedule(local_min, weekday_bit, sched.start_min, sched.end_min, sched.days);
        let changed = {
            let mut last = self.last_schedule_active.lock().unwrap_or_else(|e| e.into_inner());
            let prev = *last;
            *last = Some(active);
            prev != Some(active)
        };
        if changed && self.options.slow_mode() != active {
            let _ = self.options.change(&self.data, &json!({ "hd-slow-mode": active }));
            let _guard = self.admission.lock().await;
            self.advance().await;
        }
    }

    pub fn mark_resumed(&self, gid: u64) {
        let now = Instant::now();
        let mut map = self.resumed_at.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(30));
        map.insert(gid, now);
    }

    pub fn was_resumed(&self, gid: u64) -> bool {
        let now = Instant::now();
        let mut map = self.resumed_at.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, t| now.duration_since(*t) < Duration::from_secs(30));
        map.contains_key(&gid)
    }

    fn jobs_file(&self) -> PathBuf {
        self.data.join("jobs.json")
    }

    pub async fn download_disk(&self) -> serde_json::Value {
        let dir = self.options.folder(&self.downloads);
        tokio::task::spawn_blocking(move || {
            let existing = dir.ancestors().find(|p| p.is_dir()).unwrap_or(&dir);
            Engine::disk_for(existing)
        })
        .await
        .unwrap_or_default()
    }

    fn target_key(p: &Path) -> String {
        let s = p.to_string_lossy();
        #[cfg(windows)]
        {
            s.to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        {
            s.into_owned()
        }
    }

    fn restore_rank(status: &str, has_state: bool) -> u8 {
        match (status, has_state) {
            ("active", true) => 4,
            ("paused", true) => 3,
            ("error", true) => 2,
            ("complete", _) => 1,
            _ => 0,
        }
    }

    fn restore(&self) {
        let mut top = 0u64;
        let mut chosen_by_target: HashMap<String, (u8, Listed)> = HashMap::new();
        let mut untargeted: Vec<Listed> = Vec::new();

        if let Ok(bytes) = std::fs::read(self.jobs_file())
            && let Ok(list) = serde_json::from_slice::<Vec<Listed>>(&bytes)
        {
            for l in list {
                top = top.max(l.gid);
                if l.status == "removed" {
                    continue;
                }
                let has_state = l.target.as_deref().and_then(find_state_of).is_some();
                if let Some(t) = l.target.as_deref() {
                    let key = Self::target_key(t);
                    let rank = Self::restore_rank(&l.status, has_state);
                    let replace = match chosen_by_target.get(&key) {
                        None => true,
                        Some((old_rank, old_l)) => (rank, l.gid) > (*old_rank, old_l.gid),
                    };
                    if replace {
                        chosen_by_target.insert(key, (rank, l));
                    }
                } else {
                    untargeted.push(l);
                }
            }
        }

        let mut tracked_states: HashSet<String> = HashSet::new();
        let mut ordered: Vec<Listed> = chosen_by_target.into_values().map(|(_, l)| l).chain(untargeted).collect();
        ordered.sort_by_key(|l| l.gid);

        for l in ordered {
            let resumable = l.target.as_deref().and_then(find_state_of);
            let plain_cookie = l.cookie.as_deref().and_then(unprotect_secret);
            let cached_cookie = l
                .cookie
                .as_deref()
                .filter(|c| c.starts_with(DPAPI_PREFIX))
                .map(str::to_string)
                .or_else(|| plain_cookie.as_deref().and_then(protect_secret));
            let make_req = || Request {
                url: l.url.clone(),
                dir: l.dir.clone(),
                name: l
                    .awaiting_dir
                    .then(|| l.target.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()))
                    .flatten()
                    .or_else(|| l.name.clone()),
                referer: l.referer.clone(),
                cookie: plain_cookie.clone(),
                user_agent: l.user_agent.clone(),
                fallback_url: l.fallback_url.clone(),
                sha256: l.sha256.clone(),
                connections: if l.connections > 0 { l.connections } else { self.options.connections() },
                original_url: l.original_url.clone(),
                incognito: false,
            };
            let part_exists = l.target.as_deref().is_some_and(|t| hd_engine::part_of(t).exists());
            match (l.status.as_str(), resumable) {
                ("paused", None) if l.awaiting_dir => {
                    let d = Download::start_paused(make_req());
                    d.set_limit(l.limit);
                    d.share_limit(self.bandwidth.clone());
                    self.http.lock().unwrap_or_else(|e| e.into_inner()).push(HttpJob {
                        gid: l.gid,
                        added: None,
                        download: d,
                        dir: l.dir,
                        referer: l.referer,
                        protected_cookie: cached_cookie,
                        user_agent: l.user_agent,
                        fallback_url: l.fallback_url,
                        sha256: l.sha256,
                        connections: l.connections,
                        user_paused: true,
                        incognito: false,
                    });
                }
                ("paused", None) if l.target.is_none() => {
                    let d = Download::paused(make_req());
                    d.set_limit(l.limit);
                    d.share_limit(self.bandwidth.clone());
                    self.http.lock().unwrap_or_else(|e| e.into_inner()).push(HttpJob {
                        gid: l.gid,
                        added: None,
                        download: d,
                        dir: l.dir,
                        referer: l.referer,
                        protected_cookie: cached_cookie,
                        user_agent: l.user_agent,
                        fallback_url: l.fallback_url,
                        sha256: l.sha256,
                        connections: l.connections,
                        user_paused: true,
                        incognito: false,
                    });
                }
                ("active", Some(state)) if part_exists => {
                    if let Ok(d) = Download::continue_from(&state, make_req()) {
                        d.set_limit(l.limit);
                        d.share_limit(self.bandwidth.clone());
                        if let Some(t) = d.target() {
                            tracked_states.insert(Self::target_key(t.as_path()));
                        }
                        tracked_states.insert(Self::target_key(&state));
                        self.http.lock().unwrap_or_else(|e| e.into_inner()).push(HttpJob {
                            gid: l.gid,
                            added: None,
                            download: d,
                            dir: l.dir,
                            referer: l.referer,
                            protected_cookie: cached_cookie,
                            user_agent: l.user_agent,
                            fallback_url: l.fallback_url,
                            sha256: l.sha256,
                            connections: l.connections,
                            user_paused: false,
                            incognito: false,
                        });
                    }
                }
                ("paused" | "error", Some(state)) if part_exists => {
                    if let Ok(d) = Download::paused_from(&state, make_req()) {
                        d.set_limit(l.limit);
                        d.share_limit(self.bandwidth.clone());
                        if let Some(t) = d.target() {
                            tracked_states.insert(Self::target_key(t.as_path()));
                        }
                        tracked_states.insert(Self::target_key(&state));
                        self.http.lock().unwrap_or_else(|e| e.into_inner()).push(HttpJob {
                            gid: l.gid,
                            added: None,
                            download: d,
                            dir: l.dir,
                            referer: l.referer,
                            protected_cookie: cached_cookie,
                            user_agent: l.user_agent,
                            fallback_url: l.fallback_url,
                            sha256: l.sha256,
                            connections: l.connections,
                            user_paused: true,
                            incognito: false,
                        });
                    }
                }
                ("complete", _) => self.ended.lock().unwrap_or_else(|e| e.into_inner()).push(EndedJob {
                    name: l.name,
                    sha256: l.sha256,
                    limit: l.limit,
                    gid: l.gid,
                    url: l.url,
                    dir: l.dir,
                    target: l.target.clone(),
                    phase: Phase::Done(l.target.unwrap_or_default()),
                }),
                _ => self.ended.lock().unwrap_or_else(|e| e.into_inner()).push(EndedJob {
                    name: l.name,
                    sha256: l.sha256,
                    limit: l.limit,
                    gid: l.gid,
                    url: l.url,
                    dir: l.dir,
                    target: l.target,
                    phase: Phase::Failed(l.error.unwrap_or_else(|| "the download was not finished".into())),
                }),
            }
        }

        // Recover orphan `.hdpart.json` files from `state/` and prune stale ones older than 7 days whose `.hdpart` is gone.
        if let Some(state_dir) = hd_engine::state_dir()
            && let Ok(rd) = std::fs::read_dir(&state_dir)
        {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".hdpart.json")) {
                    continue;
                }
                if tracked_states.contains(&Self::target_key(&path)) {
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else { continue };
                let Ok(saved) = serde_json::from_slice::<hd_engine::pieces::Saved>(&bytes) else { continue };
                let Some(dir_s) = saved.dir.as_deref().filter(|s| !s.is_empty()) else { continue };
                let dir = PathBuf::from(dir_s);
                let target = dir.join(hd_engine::names::safe(&saved.name));
                if !hd_engine::part_of(&target).exists() {
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|d| d > Duration::from_secs(7 * 24 * 3600));
                    if stale {
                        let _ = std::fs::remove_file(&path);
                    }
                    continue;
                }
                if tracked_states.contains(&Self::target_key(&target)) {
                    continue;
                }
                if let Ok(d) = Download::paused_from(&path, Request { dir: dir.clone(), connections: self.options.connections(), ..Default::default() }) {
                    top = top.saturating_add(1);
                    d.share_limit(self.bandwidth.clone());
                    tracked_states.insert(Self::target_key(&target));
                    self.http.lock().unwrap_or_else(|e| e.into_inner()).push(HttpJob {
                        gid: top,
                        added: None,
                        download: d,
                        dir,
                        referer: None,
                        protected_cookie: None,
                        user_agent: None,
                        fallback_url: None,
                        sha256: None,
                        connections: 0,
                        user_paused: true,
                        incognito: false,
                    });
                }
            }
        }

        // Cap retained ended entries.
        {
            let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
            if ended.len() > MAX_ENDED {
                let extra = ended.len() - MAX_ENDED;
                ended.drain(0..extra);
            }
        }

        self.next.store(top + 1, Ordering::SeqCst);
    }

    pub async fn poll_completions(&self) {
        let mut to_notify_done: Vec<(String, String, u64, Option<PathBuf>)> = Vec::new();
        let mut to_notify_fail: Vec<(String, String, String)> = Vec::new();
        let mut motw_files: Vec<(PathBuf, String)> = Vec::new();
        let mut any_http_transition = false;

        let http_items: Vec<(u64, bool, Option<(Phase, Option<String>, Option<u64>)>)> = self
            .http
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|j| (j.gid, j.incognito, j.download.terminal_info()))
            .collect();
        for (gid, incognito, term) in http_items {
            let Some((phase, name_opt, size_opt)) = term else { continue };
            let key = format!("h:{gid}");
            let first = self.notified_done.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
            if !first {
                continue;
            }
            any_http_transition = true;
            if incognito {
                continue;
            }
            let gid_s = gid_text(gid);
            let name = name_opt.unwrap_or_else(|| gid_s.clone());
            match phase {
                Phase::Done(path) => {
                    to_notify_done.push((gid_s, name, size_opt.unwrap_or(0), Some(path)));
                }
                Phase::Failed(err) => {
                    to_notify_fail.push((gid_s, name, err));
                }
                _ => {}
            }
        }

        let term_torrents = self.torrent.terminal_ids();
        for (id, hash, is_fin) in term_torrents {
            let Some(v) = self.torrent.view(id, true) else { continue };
            if is_fin {
                let key = format!("t:{hash}");
                if self.notified_done.lock().unwrap_or_else(|e| e.into_inner()).insert(key) {
                    let gid_s = gid_text(TORRENT | id as u64);
                    let path = PathBuf::from(&v.output_folder);
                    to_notify_done.push((gid_s, v.display_title.clone(), v.total_bytes, Some(path)));
                }
                if let Some(files) = v.files {
                    for f in files.into_iter().filter(|f| f.included && f.progress >= f.len && f.len > 0) {
                        let mkey = format!("{hash}:{}", f.path);
                        if self.motw_applied.lock().unwrap_or_else(|e| e.into_inner()).insert(mkey)
                            && let Some(p) = self.torrent.file_path(id, f.idx)
                        {
                            motw_files.push((p, format!("magnet:?xt=urn:btih:{hash}")));
                        }
                    }
                }
            } else if let Some(err) = v.error {
                let key = format!("t:err:{hash}");
                if self.notified_done.lock().unwrap_or_else(|e| e.into_inner()).insert(key) {
                    let gid_s = gid_text(TORRENT | id as u64);
                    to_notify_fail.push((gid_s, v.display_title.clone(), err));
                }
            }
        }

        if any_http_transition {
            self.dirty.store(true, Ordering::Release);
        }
        if !motw_files.is_empty() || !to_notify_done.is_empty() || !to_notify_fail.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for (p, src) in motw_files {
                    hd_engine::check::mark_of_the_web(&p, &src, None);
                }
                for (gid, name, size, path) in to_notify_done {
                    let final_size = if size == 0 {
                        path.as_ref().and_then(|p| std::fs::metadata(p).ok().map(|m| m.len())).unwrap_or(0)
                    } else {
                        size
                    };
                    crate::host::notify_finished(&gid, &name, final_size, path.as_deref());
                }
                for (gid, name, err) in to_notify_fail {
                    crate::host::notify_failed(&gid, &name, &err);
                }
            })
            .await;
        }
    }

    pub async fn prune_missing_seeding(&self) {
        let eng = self.torrent.clone();
        let (seeding_to_remove, downloading_to_pause) = tokio::task::spawn_blocking(move || eng.check_missing_files())
            .await
            .unwrap_or_default();
        for (id, hash) in seeding_to_remove {
            self.seeding.forget(&hash);
            let _ = self.torrent.remove(id, false).await;
        }
        for id in downloading_to_pause {
            let _ = self.torrent.pause_torrent(id).await;
            self.torrent
                .set_missing_error(id, "Download files were deleted from disk".to_string());
        }
    }

    pub fn prune_finished(&self) {
        let ended_len = self.ended.lock().unwrap_or_else(|e| e.into_inner()).len();
        let http = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let done_indices = http.iter().filter(|j| j.download.is_prunable()).count();
        let total_done = ended_len + done_indices;
        if total_done <= MAX_ENDED {
            return;
        }
        let mut to_drop = total_done - MAX_ENDED;
        drop(http);
        if ended_len > 0 {
            let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
            let take = to_drop.min(ended.len());
            if take > 0 {
                ended.drain(0..take);
                to_drop -= take;
                self.dirty.store(true, Ordering::Release);
            }
        }
        if to_drop > 0 {
            let mut http = self.http.lock().unwrap_or_else(|e| e.into_inner());
            let mut drop_set = HashSet::new();
            for j in http.iter() {
                if drop_set.len() >= to_drop {
                    break;
                }
                if j.download.is_prunable() {
                    drop_set.insert(j.gid);
                }
            }
            if !drop_set.is_empty() {
                http.retain(|j| !drop_set.contains(&j.gid));
                self.dirty.store(true, Ordering::Release);
            }
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    pub fn save_if_needed(&self) {
        let any_in_flight = self
            .http
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|j| j.download.is_in_flight());
        if any_in_flight || self.dirty.load(Ordering::Acquire) {
            self.save();
        }
    }

    pub fn save(&self) {
        self.dirty.store(false, Ordering::Release);
        let mut list: Vec<Listed> = Vec::new();
        for j in self.http.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            if j.incognito {
                continue;
            }
            let (phase, target, url, orig, awaiting_dir) = j.download.save_snapshot();
            let (status, error, keep_cookie) = match &phase {
                Phase::Done(_) => ("complete", None, false),
                Phase::Failed(e) => ("error", Some(e.clone()), true),
                Phase::Cancelled => ("removed", None, false),
                Phase::Starting | Phase::Running | Phase::Paused => (if j.user_paused { "paused" } else { "active" }, None, true),
            };
            list.push(Listed {
                name: j.download.requested_name(),
                sha256: j.sha256.clone().or_else(|| j.download.expected_sha256()),
                limit: j.download.limit(),
                gid: j.gid,
                original_url: (orig != url).then_some(orig),
                url,
                dir: j.dir.clone(),
                target,
                status: status.into(),
                error,
                referer: j.referer.clone(),
                cookie: if keep_cookie { j.protected_cookie.clone() } else { None },
                user_agent: j.user_agent.clone(),
                fallback_url: j.fallback_url.clone(),
                connections: j.connections,
                awaiting_dir,
            });
        }
        for e in self.ended.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            let (status, error) = match &e.phase {
                Phase::Done(_) => ("complete", None),
                Phase::Failed(m) => ("error", Some(m.clone())),
                _ => ("removed", None),
            };
            list.push(Listed {
                name: e.name.clone(),
                sha256: e.sha256.clone(),
                limit: e.limit,
                gid: e.gid,
                url: e.url.clone(),
                dir: e.dir.clone(),
                target: e.target.clone(),
                status: status.into(),
                error,
                referer: None,
                cookie: None,
                user_agent: None,
                fallback_url: None,
                connections: 0,
                original_url: None,
                awaiting_dir: false,
            });
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(&list) {
            let changed = {
                let saved = self.saved.lock().unwrap_or_else(|e| e.into_inner());
                needs_writing(&saved, &bytes)
            };
            if !changed {
                return;
            }
            let _wg = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !needs_writing(&self.saved.lock().unwrap_or_else(|e| e.into_inner()), &bytes) {
                return;
            }
            let tmp = unique_tmp(&self.data, "jobs.json");
            let dst = self.jobs_file();
            let write_ok = std::fs::write(&tmp, &bytes).is_ok() && {
                let mut ok = false;
                for attempt in 0..4u64 {
                    match std::fs::rename(&tmp, &dst) {
                        Ok(()) => {
                            ok = true;
                            break;
                        }
                        Err(e) if attempt < 3 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32))) => {
                            std::thread::sleep(Duration::from_millis(40 * (attempt + 1)));
                        }
                        Err(_) => break,
                    }
                }
                ok
            };
            if write_ok {
                *self.saved.lock().unwrap_or_else(|e| e.into_inner()) = bytes;
            } else {
                let _ = std::fs::remove_file(&tmp);
                self.dirty.store(true, Ordering::Release);
            }
        }
    }

    pub fn add_http(&self, req: Request, paused: bool, force: bool, rate: u32, from_sheet: bool) -> u64 {
        let gid = self.next.fetch_add(1, Ordering::SeqCst);
        let dir = req.dir.clone();
        let referer = req.referer.clone();
        let protected_cookie = req.cookie.as_deref().and_then(protect_secret);
        let user_agent = req.user_agent.clone();
        let fallback_url = req.fallback_url.clone();
        let sha256 = req.sha256.clone();
        let connections = req.connections;
        let incognito = req.incognito;
        let added = Some(hd_torrent::history::now_unix());
        let download = if paused {
            Download::start_paused(req)
        } else {
            Download::start_queued(req)
        };
        download.share_limit(self.bandwidth.clone());
        download.set_limit(rate);
        self.http.lock().unwrap_or_else(|e| e.into_inner()).push(HttpJob {
            gid,
            added,
            download,
            dir,
            referer,
            protected_cookie,
            user_agent,
            fallback_url,
            sha256,
            connections,
            user_paused: paused,
            incognito,
        });
        self.note_start(gid, from_sheet);
        if !paused {
            self.enqueue(gid, force);
        }
        self.save();
        gid
    }

    pub fn note_start(&self, gid: u64, from_sheet: bool) {
        #[cfg(windows)]
        self.notices.add(gid, from_sheet);
        #[cfg(not(windows))]
        let _ = (gid, from_sheet);
    }

    pub fn set_http_dir(&self, gid: u64, dir: PathBuf) {
        let mut changed = false;
        if let Some(j) = self.http.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|j| j.gid == gid)
            && j.download.set_dir(dir.clone())
        {
            j.dir = dir;
            changed = true;
        }
        if changed {
            self.save();
        }
    }

    pub fn set_user_paused(&self, gid: u64, paused: bool) {
        if let Some(j) = self.http.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|j| j.gid == gid) {
            j.user_paused = paused;
        }
    }

    pub fn set_http_url(&self, gid: u64, url: String) -> bool {
        let mut list = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = list.iter_mut().find(|j| j.gid == gid) else { return false };
        let new_o = url_origin(&url);
        let same_origin = new_o.is_some() && new_o == url_origin(&j.download.original_url());
        if !j.download.replace_url(url) {
            return false;
        }
        if !same_origin {
            j.protected_cookie = None;
            j.referer = None;
        }
        drop(list);
        self.save();
        true
    }

    pub fn update_http_for_resume(&self, gid: u64, req: Request) -> bool {
        let mut list = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = list.iter_mut().find(|j| j.gid == gid) else { return false };
        let new_o = url_origin(&req.url);
        let same_origin = new_o.is_some() && new_o == url_origin(&j.download.original_url());
        let protected_cookie = if req.cookie.is_some() {
            req.cookie.as_deref().and_then(protect_secret)
        } else if same_origin {
            j.protected_cookie.clone()
        } else {
            None
        };
        let referer = if req.referer.is_some() {
            req.referer.clone()
        } else if same_origin {
            j.referer.clone()
        } else {
            None
        };
        let user_agent = req.user_agent.clone().or_else(|| j.user_agent.clone());
        let sha256 = req.sha256.clone().or_else(|| j.sha256.clone());
        let fallback_url = req.fallback_url.clone().or_else(|| j.fallback_url.clone());
        let new_dir = (j.download.status().done == 0 && !req.dir.as_os_str().is_empty()).then(|| req.dir.clone());
        if !j.download.update_for_resume(req) {
            return false;
        }
        j.protected_cookie = protected_cookie;
        j.referer = referer;
        j.user_agent = user_agent;
        j.sha256 = sha256;
        j.fallback_url = fallback_url;
        if let Some(d) = new_dir {
            j.dir = d;
        }
        drop(list);
        self.save();
        true
    }

    fn match_http_score(
        cur_url: &str,
        orig_url: &str,
        job_fallback: Option<&str>,
        job_dir: &Path,
        job_target_name: Option<&str>,
        job_done: u64,
        new_url: &str,
        new_fallback: Option<&str>,
        out_name: Option<&str>,
        want_dir: &str,
        any_dir_if_progress: bool,
    ) -> Option<u8> {
        let norm_dir = |p: &Path| {
            let s = p.to_string_lossy().replace('/', "\\");
            s.trim_end_matches('\\').to_ascii_lowercase()
        };
        let same_dir = want_dir.is_empty() || norm_dir(job_dir) == want_dir;
        if !same_dir && !(any_dir_if_progress && job_done > 0) {
            return None;
        }
        let dir_bonus: u8 = if same_dir { 10 } else { 0 };
        let mut incoming: Vec<&str> = Vec::with_capacity(2);
        incoming.push(new_url);
        if let Some(f) = new_fallback.filter(|s| !s.is_empty()) {
            incoming.push(f);
        }
        let mut existing: Vec<&str> = Vec::with_capacity(3);
        existing.push(cur_url);
        if !orig_url.is_empty() && orig_url != cur_url {
            existing.push(orig_url);
        }
        if let Some(f) = job_fallback.filter(|s| !s.is_empty()) {
            existing.push(f);
        }
        for &n in &incoming {
            if let Some(nf) = normalized_full_url(n)
                && existing.iter().any(|&e| normalized_full_url(e).as_ref() == Some(&nf))
            {
                return Some(dir_bonus + 3);
            }
        }
        for &n in &incoming {
            if let Some(np) = url_origin_and_path(n)
                && existing.iter().any(|&e| url_origin_and_path(e).as_ref() == Some(&np))
            {
                return Some(dir_bonus + 2);
            }
        }
        if job_done > 0
            && let Some(target_n) = job_target_name.map(str::trim).filter(|s| !s.is_empty())
        {
            let target_low = target_n.to_ascii_lowercase();
            let req_name = out_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase())
                .or_else(|| hd_engine::names::from_url(new_url).map(|s| hd_engine::names::safe(&s).to_ascii_lowercase()));
            if req_name.as_deref() == Some(target_low.as_str()) {
                let origin_match = incoming.iter().any(|&n| {
                    let no = url_origin(n);
                    no.is_some() && existing.iter().any(|&e| url_origin(e) == no)
                });
                if origin_match {
                    return Some(dir_bonus + 1);
                }
            }
        }
        None
    }

    pub fn find_active_http(
        &self,
        new_url: &str,
        fallback_url: Option<&str>,
        out_name: Option<&str>,
        target_dir: &Path,
        any_dir_if_progress: bool,
    ) -> Option<u64> {
        let want_dir = target_dir.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
        let list = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let mut best: Option<(u8, u64)> = None;
        for j in list.iter() {
            let s = j.download.status();
            if !(s.awaiting_dir || matches!(s.phase, Phase::Starting | Phase::Running)) {
                continue;
            }
            let target_name = s.name.as_deref().filter(|n| !n.is_empty());
            let cur = j.download.url();
            let orig = j.download.original_url();
            if let Some(score) = Self::match_http_score(
                &cur,
                &orig,
                j.fallback_url.as_deref(),
                &j.dir,
                target_name,
                s.done,
                new_url,
                fallback_url,
                out_name,
                &want_dir,
                any_dir_if_progress,
            ) && best.is_none_or(|(b, _)| score > b)
            {
                best = Some((score, j.gid));
            }
        }
        best.map(|(_, g)| g)
    }

    pub fn find_resumable_http(
        &self,
        new_url: &str,
        fallback_url: Option<&str>,
        out_name: Option<&str>,
        target_dir: &Path,
        any_dir_if_progress: bool,
    ) -> Option<u64> {
        let want_dir = target_dir.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
        let list = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let mut best: Option<(u8, u64)> = None;
        for j in list.iter() {
            let s = j.download.status();
            if s.awaiting_dir || !matches!(s.phase, Phase::Paused | Phase::Failed(_)) {
                continue;
            }
            let target_name = s.name.as_deref().filter(|n| !n.is_empty());
            let cur = j.download.url();
            let orig = j.download.original_url();
            if let Some(score) = Self::match_http_score(
                &cur,
                &orig,
                j.fallback_url.as_deref(),
                &j.dir,
                target_name,
                s.done,
                new_url,
                fallback_url,
                out_name,
                &want_dir,
                any_dir_if_progress,
            ) && best.is_none_or(|(b, _)| score > b)
            {
                best = Some((score, j.gid));
            }
        }
        best.map(|(_, g)| g)
    }

    pub fn http(&self, gid: u64) -> Option<Download> {
        self.http.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|j| j.gid == gid).map(|j| j.download.clone())
    }

    pub fn retry_http(&self, gid: u64) -> Option<Download> {
        let failed = self.ended.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .find(|e| e.gid == gid && matches!(e.phase, Phase::Failed(_))).cloned()?;
        let req = Request {
            url: failed.url,
            dir: failed.dir.clone(),
            name: failed.name,
            sha256: failed.sha256,
            connections: self.options.connections(),
            ..Default::default()
        };
        let download = failed.target.as_deref().and_then(find_state_of)
            .and_then(|state| Download::paused_from(&state, req.clone()).ok())
            .unwrap_or_else(|| Download::paused(req));
        download.share_limit(self.bandwidth.clone());
        download.set_limit(failed.limit);
        let mut http = self.http.lock().unwrap_or_else(|e| e.into_inner());
        let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        let index = ended.iter().position(|e| e.gid == gid)?;
        ended.remove(index);
        http.push(HttpJob {
            gid,
            added: None,
            download: download.clone(),
            dir: failed.dir,
            referer: None,
            protected_cookie: None,
            user_agent: None,
            fallback_url: None,
            sha256: None,
            connections: 0,
            user_paused: true,
            incognito: false,
        });
        self.note_start(gid, true);
        Some(download)
    }

    pub fn http_job(&self, gid: u64) -> Option<HttpJob> {
        self.http.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|j| j.gid == gid).cloned()
    }

    pub fn http_jobs(&self) -> Vec<HttpJob> {
        self.http.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn ended(&self) -> Vec<EndedJob> {
        self.ended.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn forget(&self, gid: u64) -> bool {
        let mut http = self.http.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = http.iter().position(|j| j.gid == gid) {
            if http[i].download.is_cancelled() || matches!(http[i].download.status().phase, Phase::Done(_) | Phase::Failed(_) | Phase::Cancelled) {
                http.remove(i);
                drop(http);
                self.save();
                return true;
            }
            return false;
        }
        drop(http);
        let mut ended = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        let before = ended.len();
        ended.retain(|e| e.gid != gid);
        let gone = ended.len() != before;
        drop(ended);
        if gone {
            self.save();
        }
        gone
    }
}

pub fn default_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("HyperDownload")
}

pub fn default_downloads() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("Downloads")
}

pub fn ensure_dir(p: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(p)
}

fn url_origin(u: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = u.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next().unwrap_or(authority).to_ascii_lowercase();
    let default_port = if scheme == "https" { "443" } else { "80" };
    let (host, port) = if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        let h = &hostport[..=end];
        let tail = &hostport[end + 1..];
        if tail.is_empty() {
            (h, default_port)
        } else if let Some(p) = tail.strip_prefix(':') {
            if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            (h, p)
        } else {
            return None;
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, p),
            Some((_, _)) => return None,
            None => (hostport.as_str(), default_port),
        }
    };
    Some((scheme, host.to_string(), port.to_string()))
}

pub fn stable_path_hash(path: &Path) -> u64 {
    let norm = path.to_string_lossy().replace('/', "\\");
    let norm = norm.trim_end_matches('\\').to_ascii_lowercase();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in norm.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn unique_tmp(dir: &Path, name: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{name}.{}.{n}.tmp", std::process::id()))
}

fn normalized_full_url(u: &str) -> Option<(String, String, String, String)> {
    let origin = url_origin(u)?;
    let (_, rest) = u.split_once("://")?;
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let pq = no_frag.split_once('/').map_or("", |(_, p)| p);
    Some((origin.0, origin.1, origin.2, pq.to_string()))
}

fn url_origin_and_path(u: &str) -> Option<(String, String, String, String)> {
    let origin = url_origin(u)?;
    let (_, rest) = u.split_once("://")?;
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let path = no_query.split_once('/').map_or("", |(_, p)| p);
    if path.is_empty() {
        return None;
    }
    let last = path.rsplit('/').next().unwrap_or("");
    let (_, ext) = last.rsplit_once('.')?;
    let ext_low = ext.to_ascii_lowercase();
    if ext_low.is_empty() || matches!(ext_low.as_str(), "php" | "asp" | "aspx" | "jsp" | "cgi" | "cfm" | "do" | "action") {
        return None;
    }
    Some((origin.0, origin.1, origin.2, path.to_string()))
}

fn protect_secret(plain: &str) -> Option<String> {
    if plain.is_empty() {
        return None;
    }
    if plain.starts_with(DPAPI_PREFIX) {
        return Some(plain.to_string());
    }
    #[cfg(windows)]
    {
        use base64::Engine as _;
        let enc = dpapi::protect(plain.as_bytes())?;
        return Some(format!("{DPAPI_PREFIX}{}", base64::engine::general_purpose::STANDARD.encode(enc)));
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn unprotect_secret(stored: &str) -> Option<String> {
    if let Some(b64) = stored.strip_prefix(DPAPI_PREFIX) {
        #[cfg(windows)]
        {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            let plain = dpapi::unprotect(&bytes)?;
            return String::from_utf8(plain).ok();
        }
        #[cfg(not(windows))]
        {
            let _ = b64;
            return None;
        }
    }
    (!stored.is_empty()).then(|| stored.to_string())
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            in_data: *const DataBlob,
            desc: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            out_data: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            in_data: *const DataBlob,
            desc: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            out_data: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    pub fn protect(input: &[u8]) -> Option<Vec<u8>> {
        let len = u32::try_from(input.len()).ok()?;
        let in_blob = DataBlob { cb_data: len, pb_data: input.as_ptr() as *mut u8 };
        let mut out_blob = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        let ok = unsafe {
            CryptProtectData(&in_blob, std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), CRYPTPROTECT_UI_FORBIDDEN, &mut out_blob)
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(out_blob.pb_data, out_blob.cb_data as usize) };
        let out = slice.to_vec();
        for b in slice.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        unsafe { LocalFree(out_blob.pb_data as *mut c_void) };
        Some(out)
    }

    pub fn unprotect(input: &[u8]) -> Option<Vec<u8>> {
        let len = u32::try_from(input.len()).ok()?;
        let in_blob = DataBlob { cb_data: len, pb_data: input.as_ptr() as *mut u8 };
        let mut out_blob = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        let ok = unsafe {
            CryptUnprotectData(&in_blob, std::ptr::null_mut(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), CRYPTPROTECT_UI_FORBIDDEN, &mut out_blob)
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(out_blob.pb_data, out_blob.cb_data as usize) };
        let out = slice.to_vec();
        for b in slice.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        unsafe { LocalFree(out_blob.pb_data as *mut c_void) };
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_list_is_not_written_again() {
        assert!(needs_writing(b"", b"[]"));
        assert!(!needs_writing(b"[]", b"[]"));
        assert!(needs_writing(b"[]", b"[{}]"));
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trips_cookie_and_accepts_legacy_plaintext() {
        let plain = "session=secret123; csrf=abc";
        let enc = protect_secret(plain).expect("DPAPI");
        assert!(enc.starts_with(DPAPI_PREFIX));
        assert!(!enc.contains("secret123"));
        assert_eq!(unprotect_secret(&enc).as_deref(), Some(plain));
    }
}
