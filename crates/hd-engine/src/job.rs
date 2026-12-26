//! One download: a leader thread that looks at the file, makes the pieces and keeps the books, and a worker thread per connection that
//! fetches a piece and writes it in its place. A worker that has finished its piece takes half of the biggest piece left.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::net::{self, Fail};
use crate::pieces::{self, Piece, Saved};
use crate::{DEFAULT_CONNECTIONS, PART_EXT, Request, names};

/// Where a download is.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// Looking at the file (its size, its name).
    Starting,
    Running,
    Paused,
    Done(PathBuf),
    Failed(String),
    Cancelled,
}

/// A look at a download.
#[derive(Clone, Debug)]
pub struct Status {
    pub phase: Phase,
    /// The file's name, once known.
    pub name: Option<String>,
    pub total: Option<u64>,
    pub done: u64,
    /// Bytes a second, over the last seconds.
    pub speed: u64,
    pub connections: usize,
    /// Whether a pause keeps what was fetched (the server answers ranges and said the size).
    pub resumable: bool,
    /// Whether the download is waiting to reconnect after a dropped connection.
    pub reconnecting: bool,
    /// Seconds until the next reconnect attempt, when waiting to reconnect.
    pub retry_in: Option<u64>,
    /// How many consecutive reconnect attempts happened since the last received bytes.
    pub retries: u32,
    /// The most recent transient or fatal error message, if any.
    pub last_error: Option<String>,
    /// True while a newly added download waits paused for the user to confirm where to save it.
    pub awaiting_dir: bool,
    /// The file's pieces in order, each with what is written of it and whether a connection is on it now.
    pub segments: Vec<Segment>,
}

/// One piece of a download: its bytes `start..end`, how many of them are written from `start`, and whether a connection works on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub done: u64,
    pub active: bool,
}

/// The pieces as [`Status::segments`] gives them, in the file's order.
fn segments_of(b: &Book) -> Vec<Segment> {
    if b.pieces.is_empty() {
        let end = b.total.unwrap_or(b.streamed).max(b.streamed);
        return if end == 0 {
            Vec::new()
        } else {
            vec![Segment { start: 0, end, done: b.streamed, active: b.phase == Phase::Running }]
        };
    }
    let mut out: Vec<Segment> = b
        .pieces
        .iter()
        .enumerate()
        .map(|(i, p)| Segment {
            start: p.start,
            end: p.end,
            done: p.done.min(p.end.saturating_sub(p.start)),
            active: b.busy.get(i).copied().unwrap_or(false),
        })
        .collect();
    out.sort_by_key(|s| s.start);
    out
}

#[derive(Clone, Debug)]
enum Fatal {
    Refused(String),
    Hard(String),
}

struct Book {
    req: Request,
    phase: Phase,
    finished: Option<std::time::SystemTime>,
    url: String,
    original_url: String,
    name: Option<String>,
    target: Option<PathBuf>,
    total: Option<u64>,
    ranges: bool,
    validator: Option<String>,
    pieces: Vec<Piece>,
    busy: Vec<bool>,
    streamed: u64,
    workers: usize,
    /// True once the server rejected extra concurrent connections (403/429), so no more workers are added.
    capped: bool,
    last_error: Option<String>,
    fatal_error: Option<Fatal>,
    need_reprobe: bool,
    fruitless: u32,
    retries: u32,
    reconnecting: bool,
    retry_at: Option<Instant>,
    tried_original: bool,
    orig_refreshes: u32,
    last_orig_probe_done: u64,
    tried_fallback: bool,
    resume_requested: bool,
    dir: PathBuf,
    awaiting_dir: bool,
    speed: u64,
}

struct Shared {
    global: std::sync::OnceLock<crate::Limit>,
    limit: crate::Limit,
    book: Mutex<Book>,
    changed: Condvar,
    pause: AtomicBool,
    cancel: AtomicBool,
    /// The run the book belongs to. A pause or a cancel does not wait for a connection that hangs: it advances the run, and
    /// workers from an earlier run touch neither the book nor the file any more.
    run: AtomicU64,
    /// Held shared while a worker writes, so that no run is left in the middle of a write.
    writing: RwLock<()>,
}

impl Shared {
    fn new(req: Request) -> Shared {
        let url = req.url.clone();
        let original_url = req.original_url.clone().filter(|u| !u.is_empty()).unwrap_or_else(|| url.clone());
        let dir = req.dir.clone();
        Shared {
            global: Default::default(),
            limit: crate::Limit::new(0),
            book: Mutex::new(Book::new_with_origin(req, url, original_url, dir)),
            changed: Condvar::new(),
            pause: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            run: AtomicU64::new(0),
            writing: RwLock::new(()),
        }
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || self.pause.load(Ordering::SeqCst)
    }

    fn book_of(&self, run: u64) -> Option<MutexGuard<'_, Book>> {
        let b = self.book.lock().unwrap_or_else(|e| e.into_inner());
        (self.run.load(Ordering::SeqCst) == run).then_some(b)
    }

    fn leave_run(&self) {
        let _writing = self.writing.write().unwrap_or_else(|e| e.into_inner());
        let _book = self.book.lock().unwrap_or_else(|e| e.into_inner());
        self.run.fetch_add(1, Ordering::SeqCst);
    }
}

/// A running (or paused, or finished) download. Clones steer the same download.
#[derive(Clone)]
pub struct Download {
    shared: Arc<Shared>,
}

const MAX_FRUITLESS: u32 = 6;
const MAX_BACKOFF_SECS: u64 = 30;
const MAX_NON_RANGE_RETRIES: u32 = 10;
const MAX_PROBE_RETRIES: u32 = 20;
const MAX_REPROBES: u32 = 5;
const MAX_ORIG_REFRESHES: u32 = 5;
const ORIG_REFRESH_PROGRESS_BYTES: u64 = 1024 * 1024;
const BUF: usize = 256 * 1024;
const LEAVE_AFTER: Duration = Duration::from_millis(500);
const LOOK_EVERY: Duration = Duration::from_millis(100);
const _: () = assert!((BUF as u64) < pieces::MIN_PIECE);

fn backoff_secs(tries: u32) -> u64 {
    (1u64 << tries.saturating_sub(1).min(5)).min(MAX_BACKOFF_SECS)
}

fn record_transient_error(b: &mut Book, err: String, hint: Option<Duration>) -> Instant {
    b.last_error = Some(err);
    let now = Instant::now();
    if let Some(at) = b.retry_at.filter(|&t| t > now) {
        b.reconnecting = true;
        return at;
    }
    b.retries = b.retries.saturating_add(1);
    let delay = hint
        .unwrap_or_else(|| Duration::from_secs(backoff_secs(b.retries)))
        .clamp(Duration::from_secs(1), Duration::from_secs(MAX_BACKOFF_SECS));
    let at = now + delay;
    b.reconnecting = true;
    b.retry_at = Some(at);
    at
}

fn clear_reconnect(b: &mut Book) {
    b.fruitless = 0;
    b.retries = 0;
    b.reconnecting = false;
    b.retry_at = None;
    b.last_error = None;
    b.tried_original = false;
    b.tried_fallback = false;
}

impl Download {
    /// A new paused job has no partial file and must not contact the server until Resume.
    pub fn paused(req: Request) -> Download {
        Self::start_paused_with_awaiting(req, false)
    }

    /// Creates a new download paused while awaiting the user's save-folder confirmation.
    pub fn start_paused(req: Request) -> Download {
        Self::start_paused_with_awaiting(req, true)
    }

    /// Creates a new download paused in the concurrency queue (`awaiting_dir = false`).
    pub fn start_queued(req: Request) -> Download {
        Self::start_paused_with_awaiting(req, false)
    }

    fn start_paused_with_awaiting(req: Request, awaiting_dir: bool) -> Download {
        let d = Download::new(req.clone());
        {
            let mut b = d.shared.book.lock().unwrap_or_else(|e| e.into_inner());
            b.phase = Phase::Paused;
            b.awaiting_dir = awaiting_dir;
            if let Some(n) = &req.name {
                let safe = names::safe(n);
                b.name = Some(safe.clone());
                b.target = Some(b.dir.join(safe));
            }
        }
        d
    }

    /// Starts a new download.
    pub fn start(req: Request) -> Download {
        let d = Download::new(req);
        d.spawn_leader(None);
        d
    }

    /// Changes the destination folder of a download that has not started writing bytes yet.
    pub fn set_dir(&self, dir: PathBuf) -> bool {
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(b.phase, Phase::Paused) && b.done() == 0 {
            b.dir = dir.clone();
            b.req.dir = dir;
            if let Some(name) = b.name.clone() {
                b.target = Some(b.dir.join(name));
            }
            return true;
        }
        false
    }

    pub fn dir(&self) -> PathBuf {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).dir.clone()
    }

    /// Lightweight metadata pre-probe for a paused `awaiting_dir` HTTP download.
    pub fn probe_metadata(&self) -> (Option<String>, Option<u64>) {
        let req = {
            let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(b.phase, Phase::Paused) || !b.awaiting_dir {
                return (b.name.clone(), b.total);
            }
            if b.total.is_some()
                && b.name
                    .as_deref()
                    .is_some_and(|n| !n.is_empty() && n.rsplit_once('.').is_some_and(|(_, ext)| !ext.is_empty() && ext.len() <= 10))
            {
                return (b.name.clone(), b.total);
            }
            b.req.clone()
        };
        let agent = net::agent_with_read_timeout(Duration::from_secs(8));
        let Some((_final_url, probed_name, probed_total)) = net::probe_meta(&agent, &req) else {
            let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
            return (b.name.clone(), b.total);
        };
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(b.phase, Phase::Paused) && b.awaiting_dir {
            if let Some(n) = probed_name {
                let safe = names::safe(&n);
                if !safe.is_empty() {
                    b.name = Some(safe.clone());
                    b.target = Some(b.dir.join(safe));
                }
            }
            if probed_total.is_some() {
                b.total = probed_total;
            }
        }
        (b.name.clone(), b.total)
    }

    /// Goes on with a download from its `.hdpart.json`.
    pub fn continue_from(state: &Path, mut req: Request) -> std::io::Result<Download> {
        let saved: Saved = serde_json::from_slice(&std::fs::read(state)?).map_err(std::io::Error::other)?;
        let had_url = !req.url.is_empty();
        if !had_url {
            req.url = saved.url.clone();
        }
        if req.original_url.is_none() && !had_url {
            req.original_url = saved.original_url.clone();
        }
        if req.dir.as_os_str().is_empty() {
            req.dir = saved
                .dir
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| state.parent().map(Path::to_path_buf))
                .unwrap_or_default();
        }
        let d = Download::new(req.clone());
        {
            let mut b = d.shared.book.lock().unwrap_or_else(|e| e.into_inner());
            let safe_name = names::safe(&saved.name);
            if !had_url
                && let Some(orig) = saved.original_url.clone().filter(|u| !u.is_empty())
            {
                b.original_url = orig.clone();
                b.req.original_url = Some(orig);
            }
            b.name = Some(safe_name.clone());
            b.target = Some(req.dir.join(&safe_name));
            b.total = saved.total;
            b.ranges = true;
            b.validator = saved.validator.clone();
            b.busy = vec![false; saved.pieces.len()];
            b.pieces = saved.pieces.clone();
        }
        let mut seeded_saved = saved;
        if had_url {
            seeded_saved.url = req.url.clone();
            seeded_saved.original_url = req.original_url.clone().or_else(|| Some(req.url.clone()));
        }
        d.spawn_leader(Some(seeded_saved));
        Ok(d)
    }

    /// A download from its `.hdpart.json`, paused.
    pub fn paused_from(state: &Path, mut req: Request) -> std::io::Result<Download> {
        let saved: Saved = serde_json::from_slice(&std::fs::read(state)?).map_err(std::io::Error::other)?;
        let had_url = !req.url.is_empty();
        if !had_url {
            req.url = saved.url.clone();
        }
        if req.original_url.is_none() && !had_url {
            req.original_url = saved.original_url.clone();
        }
        if req.dir.as_os_str().is_empty() {
            req.dir = saved
                .dir
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| state.parent().map(Path::to_path_buf))
                .unwrap_or_default();
        }
        let d = Download::new(req.clone());
        {
            let mut b = d.shared.book.lock().unwrap_or_else(|e| e.into_inner());
            let safe_name = names::safe(&saved.name);
            b.phase = Phase::Paused;
            if !had_url
                && let Some(orig) = saved.original_url.clone().filter(|u| !u.is_empty())
            {
                b.original_url = orig.clone();
                b.req.original_url = Some(orig);
            }
            b.name = Some(safe_name.clone());
            b.target = Some(req.dir.join(&safe_name));
            b.total = saved.total;
            b.ranges = true;
            b.validator = saved.validator.clone();
            b.busy = vec![false; saved.pieces.len()];
            b.pieces = saved.pieces;
        }
        Ok(d)
    }

    pub fn target(&self) -> Option<PathBuf> {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).target.clone()
    }

    pub fn url(&self) -> String {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).url.clone()
    }

    pub fn original_url(&self) -> String {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).original_url.clone()
    }

    pub fn awaiting_dir(&self) -> bool {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).awaiting_dir
    }

    pub fn set_awaiting_dir(&self, awaiting: bool) {
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if b.done() == 0 {
            if matches!(b.phase, Phase::Paused) {
                b.awaiting_dir = awaiting;
            } else if matches!(b.phase, Phase::Failed(_)) {
                b.phase = Phase::Paused;
                b.fatal_error = None;
                b.awaiting_dir = awaiting;
                clear_reconnect(&mut b);
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.load(Ordering::SeqCst)
    }

    pub fn is_active_not_reconnecting(&self) -> bool {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        matches!(b.phase, Phase::Starting | Phase::Running) && !b.reconnecting
    }

    pub fn is_prunable(&self) -> bool {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        let resumable = b.ranges && b.total.is_some();
        matches!(b.phase, Phase::Done(_) | Phase::Cancelled)
            || (matches!(b.phase, Phase::Failed(_)) && !resumable)
    }

    pub fn is_in_flight(&self) -> bool {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        matches!(b.phase, Phase::Starting | Phase::Running)
    }

    pub fn save_snapshot(&self) -> (Phase, Option<PathBuf>, String, String, bool) {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        (b.phase.clone(), b.target.clone(), b.url.clone(), b.original_url.clone(), b.awaiting_dir)
    }

    pub fn terminal_info(&self) -> Option<(Phase, Option<String>, Option<u64>)> {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        match &b.phase {
            Phase::Done(_) | Phase::Failed(_) => Some((b.phase.clone(), b.name.clone(), b.total.or_else(|| Some(b.done())))),
            _ => None,
        }
    }

    /// Replaces the download URL (e.g. "Paste fresh link to resume" on expired hosts) while keeping saved `.hdpart` progress.
    /// Clears `cookie`/`referer` on cross-origin changes or HTTPS→HTTP downgrades. Only allowed while paused or failed.
    pub fn replace_url(&self, new_url: String) -> bool {
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(b.phase, Phase::Paused | Phase::Failed(_)) {
            return false;
        }
        let old_origin = net::url_origin(&b.original_url);
        let new_origin = net::url_origin(&new_url);
        let same_origin = new_origin.is_some() && new_origin == old_origin;
        let ref_downgrade = b.req.referer.as_deref().is_some_and(|r| r.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")))
            && new_origin.as_ref().is_some_and(|(s, _, _)| s == "http");
        if !same_origin {
            b.req.cookie = None;
            b.req.referer = None;
        } else if ref_downgrade {
            b.req.referer = None;
        }
        b.url = new_url.clone();
        b.original_url = new_url.clone();
        b.req.url = new_url.clone();
        b.req.original_url = Some(new_url.clone());
        b.fatal_error = None;
        clear_reconnect(&mut b);
        let target_opt = b.target.clone();
        drop(b);
        if let Some(target) = target_opt {
            let dest = state_of(&target);
            if let Ok(bytes) = std::fs::read(&dest)
                && let Ok(mut saved) = serde_json::from_slice::<Saved>(&bytes)
            {
                saved.url = new_url.clone();
                saved.original_url = Some(new_url);
                write_state(&target, &saved);
            }
        }
        true
    }

    /// Updates a paused or failed download with fresh request fields when a matching link is re-added.
    pub fn update_for_resume(&self, incoming: Request) -> bool {
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(b.phase, Phase::Paused | Phase::Failed(_)) {
            return false;
        }
        let new_url = incoming.url.clone();
        let new_orig = incoming.original_url.clone().filter(|u| !u.is_empty()).unwrap_or_else(|| new_url.clone());
        let new_o = net::url_origin(&new_orig);
        let same_origin = new_o.is_some() && new_o == net::url_origin(&b.original_url);
        b.url = new_url.clone();
        b.original_url = new_orig.clone();
        b.req.url = new_url;
        b.req.original_url = Some(new_orig);
        if incoming.cookie.is_some() || !same_origin {
            b.req.cookie = incoming.cookie;
        }
        if incoming.referer.is_some() || !same_origin {
            b.req.referer = incoming.referer;
        }
        if incoming.user_agent.is_some() {
            b.req.user_agent = incoming.user_agent;
        }
        if incoming.sha256.is_some() {
            b.req.sha256 = incoming.sha256;
        }
        if incoming.fallback_url.is_some() {
            b.req.fallback_url = incoming.fallback_url;
        }
        if b.done() == 0 && !incoming.dir.as_os_str().is_empty() {
            b.dir = incoming.dir.clone();
            b.req.dir = incoming.dir;
            if let Some(name) = b.name.clone() {
                b.target = Some(b.dir.join(name));
            }
        }
        b.fatal_error = None;
        clear_reconnect(&mut b);
        true
    }

    pub fn verified_sha256(&self) -> Option<String> {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        let expected = b.req.sha256.as_deref()?;
        matches!(b.phase, Phase::Done(_)).then(|| expected.trim().to_string())
    }

    pub fn finished(&self) -> Option<std::time::SystemTime> {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).finished
    }

    fn new(req: Request) -> Download {
        Download { shared: Arc::new(Shared::new(req)) }
    }

    /// Attach the shared budget before the first resume. Later changes use the same handle.
    pub fn share_limit(&self, global: crate::Limit) {
        let _ = self.shared.global.set(global);
    }

    pub fn set_limit(&self, rate: u32) {
        self.shared.limit.set(rate);
    }

    pub fn limit(&self) -> u32 {
        self.shared.limit.rate()
    }

    pub fn requested_name(&self) -> Option<String> {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).req.name.clone()
    }

    pub fn expected_sha256(&self) -> Option<String> {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).req.sha256.clone()
    }

    pub fn phase(&self) -> Phase {
        self.shared.book.lock().unwrap_or_else(|e| e.into_inner()).phase.clone()
    }

    pub fn status(&self) -> Status {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        let retry_in = if b.reconnecting && matches!(b.phase, Phase::Starting | Phase::Running) {
            b.retry_at.map(|at| {
                let d = at.saturating_duration_since(Instant::now());
                (d.as_millis() as u64).div_ceil(1000)
            })
        } else {
            None
        };
        Status {
            phase: b.phase.clone(),
            name: b.name.clone(),
            total: b.total,
            done: b.done(),
            speed: if b.phase == Phase::Running && !b.reconnecting { b.speed } else { 0 },
            connections: b.workers,
            resumable: b.ranges && b.total.is_some(),
            reconnecting: b.reconnecting && matches!(b.phase, Phase::Starting | Phase::Running),
            retry_in,
            retries: b.retries,
            last_error: b.last_error.clone(),
            awaiting_dir: b.awaiting_dir,
            segments: segments_of(&b),
        }
    }

    pub fn pause(&self) {
        let b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(b.phase, Phase::Running | Phase::Starting) {
            self.shared.pause.store(true, Ordering::SeqCst);
            self.shared.changed.notify_all();
        }
    }

    pub fn resume(&self) {
        let saved = {
            let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(b.phase, Phase::Starting | Phase::Running) {
                if self.shared.pause.load(Ordering::SeqCst) {
                    self.shared.pause.store(false, Ordering::SeqCst);
                    b.resume_requested = true;
                    self.shared.changed.notify_all();
                }
                return;
            }
            if !matches!(b.phase, Phase::Paused | Phase::Failed(_)) {
                return;
            }
            self.shared.pause.store(false, Ordering::SeqCst);
            b.resume_requested = false;
            b.phase = Phase::Starting;
            b.fatal_error = None;
            b.need_reprobe = false;
            b.awaiting_dir = false;
            clear_reconnect(&mut b);
            b.saved()
        };
        self.spawn_leader(saved);
    }

    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::SeqCst);
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(b.phase, Phase::Paused | Phase::Failed(_)) {
            if !b.awaiting_dir
                && let Some(t) = &b.target
            {
                remove_part(t);
            }
            b.phase = Phase::Cancelled;
            b.awaiting_dir = false;
            b.reconnecting = false;
            b.retry_at = None;
        }
        self.shared.changed.notify_all();
    }

    pub fn wait(&self) -> Status {
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        while matches!(b.phase, Phase::Starting | Phase::Running) {
            b = self.shared.changed.wait(b).unwrap_or_else(|e| e.into_inner());
        }
        drop(b);
        self.status()
    }

    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut b = self.shared.book.lock().unwrap_or_else(|e| e.into_inner());
        while matches!(b.phase, Phase::Starting | Phase::Running) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let (guard, _) = self.shared.changed.wait_timeout(b, left).unwrap_or_else(|e| e.into_inner());
            b = guard;
        }
        true
    }

    fn spawn_leader(&self, saved: Option<Saved>) {
        let shared = self.shared.clone();
        thread::spawn(move || {
            let mut next_saved = saved;
            loop {
                let end = lead(&shared, next_saved.take());
                let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(end, Phase::Paused) && b.resume_requested && !shared.cancel.load(Ordering::SeqCst) {
                    b.resume_requested = false;
                    shared.pause.store(false, Ordering::SeqCst);
                    b.phase = Phase::Starting;
                    b.fatal_error = None;
                    b.need_reprobe = false;
                    clear_reconnect(&mut b);
                    next_saved = b.saved();
                    continue;
                }
                if matches!(end, Phase::Done(_)) {
                    b.finished = Some(std::time::SystemTime::now());
                    let done_bytes = b.done();
                    b.streamed = b.total.unwrap_or(done_bytes);
                }
                if matches!(end, Phase::Done(_) | Phase::Cancelled) {
                    b.req.cookie = None;
                    b.pieces.clear();
                    b.busy.clear();
                }
                b.resume_requested = false;
                b.phase = end;
                b.workers = 0;
                b.reconnecting = false;
                b.retry_at = None;
                shared.changed.notify_all();
                break;
            }
        });
    }
}

impl Book {
    fn new_with_origin(req: Request, url: String, original_url: String, dir: PathBuf) -> Book {
        Book {
            req,
            phase: Phase::Starting,
            finished: None,
            url,
            original_url,
            name: None,
            target: None,
            total: None,
            ranges: false,
            validator: None,
            pieces: Vec::new(),
            busy: Vec::new(),
            streamed: 0,
            workers: 0,
            capped: false,
            last_error: None,
            fatal_error: None,
            need_reprobe: false,
            fruitless: 0,
            retries: 0,
            reconnecting: false,
            retry_at: None,
            tried_original: false,
            orig_refreshes: 0,
            last_orig_probe_done: 0,
            tried_fallback: false,
            resume_requested: false,
            dir,
            awaiting_dir: false,
            speed: 0,
        }
    }

    fn done(&self) -> u64 {
        if self.pieces.is_empty() {
            self.streamed
        } else {
            self.pieces.iter().map(|p| p.done).sum()
        }
    }

    fn saved(&self) -> Option<Saved> {
        (!self.req.incognito && self.ranges && self.total.is_some() && !self.pieces.is_empty()).then(|| Saved {
            url: self.url.clone(),
            name: self.name.clone().unwrap_or_default(),
            total: self.total,
            pieces: self.pieces.clone(),
            validator: self.validator.clone(),
            dir: Some(self.dir.display().to_string()),
            original_url: (self.original_url != self.url).then(|| self.original_url.clone()),
        })
    }
}

pub fn part_of(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_owned();
    s.push(".");
    s.push(PART_EXT);
    PathBuf::from(s)
}

fn legacy_state_of(target: &Path) -> PathBuf {
    let mut s = part_of(target).into_os_string();
    s.push(".json");
    PathBuf::from(s)
}

fn target_hash(target: &Path) -> String {
    use sha2::{Digest, Sha256};
    let s = target.to_string_lossy();
    #[cfg(windows)]
    let key = s.to_ascii_lowercase();
    #[cfg(not(windows))]
    let key = s.into_owned();
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

pub fn state_of(target: &Path) -> PathBuf {
    if let Some(dir) = crate::state_dir() {
        return dir.join(format!("{}.hdpart.json", target_hash(target)));
    }
    legacy_state_of(target)
}

pub fn find_state_of(target: &Path) -> Option<PathBuf> {
    let primary = state_of(target);
    if primary.exists() {
        return Some(primary);
    }
    let legacy = legacy_state_of(target);
    if legacy != primary && legacy.exists() {
        return Some(legacy);
    }
    None
}

fn remove_part(target: &Path) {
    let _ = std::fs::remove_file(part_of(target));
    let _ = std::fs::remove_file(state_of(target));
    let _ = std::fs::remove_file(legacy_state_of(target));
}

fn write_state(target: &Path, saved: &Saved) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Ok(bytes) = serde_json::to_vec(saved) {
        let dest = state_of(target);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp = dest.as_os_str().to_owned();
        tmp.push(format!(".{}.{n}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        if std::fs::write(&tmp, bytes).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let mut ok = false;
        for attempt in 0..4u64 {
            match std::fs::rename(&tmp, &dest) {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(e) if attempt < 3 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32))) => {
                    std::thread::sleep(Duration::from_millis(30 * (attempt + 1)));
                }
                Err(_) => break,
            }
        }
        if ok {
            let legacy = legacy_state_of(target);
            if legacy != dest {
                let _ = std::fs::remove_file(legacy);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn sync_and_write_state(file: &File, target: &Path, saved: &Saved) {
    let _ = file.sync_all();
    write_state(target, saved);
}

fn validate_part_file(target: &Path, pieces: &mut [Piece]) -> bool {
    let Ok(meta) = std::fs::metadata(part_of(target)) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let file_len = meta.len();
    for p in pieces.iter_mut() {
        if p.start >= file_len {
            p.done = 0;
        } else {
            p.done = p.done.min(file_len - p.start).min(p.end.saturating_sub(p.start));
        }
    }
    true
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut at: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        at += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], at: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, at)
}

#[cfg(windows)]
fn free_space(dir: &Path) -> Option<u64> {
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
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut avail: u64 = 0;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(avail)
}

#[cfg(not(windows))]
fn free_space(_dir: &Path) -> Option<u64> {
    None
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn gdrive_download_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let (path_part, query) = match no_frag.split_once('?') {
        Some((p, q)) => (p, q),
        None => (no_frag, ""),
    };
    let (host, path) = match path_part.split_once('/') {
        Some((h, p)) => (h, p),
        None => (path_part, ""),
    };
    if !host.eq_ignore_ascii_case("drive.google.com") {
        return None;
    }
    let id = if let Some(after) = path.strip_prefix("file/d/") {
        after.split('/').next().filter(|s| !s.is_empty())?
    } else if path == "open" {
        query_param(query, "id").filter(|s| !s.is_empty())?
    } else if path == "uc" {
        if let Some(export) = query_param(query, "export")
            && export != "download"
        {
            return None;
        }
        query_param(query, "id").filter(|s| !s.is_empty())?
    } else {
        return None;
    };
    let mut out = format!("https://drive.usercontent.google.com/download?id={id}&export=download&confirm=t");
    if let Some(rk) = query_param(query, "resourcekey").filter(|s| !s.is_empty()) {
        out.push_str("&resourcekey=");
        out.push_str(rk);
    }
    Some(out)
}

fn prepare_probe(url: &str, fallback_url: Option<&str>, rewrite: impl Fn(&str) -> Option<String>) -> (String, Option<String>) {
    match rewrite(url) {
        Some(direct) => (direct, fallback_url.map(str::to_string).or_else(|| Some(url.to_string()))),
        None => (url.to_string(), fallback_url.map(str::to_string)),
    }
}

fn connections(req: &Request) -> usize {
    if req.connections == 0 { DEFAULT_CONNECTIONS } else { req.connections }
}

fn tries_fallback(tries: u32, has_fallback: bool) -> bool {
    has_fallback && tries >= 2
}

fn probe_with_fallback(shared: &Arc<Shared>, agent: &ureq::Agent, rewrite: impl Fn(&str) -> Option<String>) -> Result<net::Probe, Phase> {
    let (req, mut fallback) = {
        let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
        let (first, fb) = prepare_probe(&b.url, b.req.fallback_url.as_deref(), rewrite);
        b.url = first;
        (b.req.clone(), fb)
    };
    let mut retried_403 = false;
    loop {
        let (url, orig_url, tried_orig) = {
            let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            (b.url.clone(), b.original_url.clone(), b.tried_original)
        };
        let Some(looked) = probe_or_stop(shared, agent, net::for_url(&req, &url)) else {
            return Err(stop_early(shared));
        };
        match looked {
            Ok(p) => {
                let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                b.reconnecting = false;
                b.retry_at = None;
                b.retries = 0;
                return Ok(p);
            }
            Err(Fail::Blocked(msg)) => return Err(Phase::Failed(msg)),
            Err(Fail::Refused(_)) if fallback.is_some() => {
                let to = fallback.take().unwrap_or_default();
                let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                b.tried_fallback = true;
                b.url = to;
                continue;
            }
            Err(Fail::Refused(_)) if url != orig_url && !tried_orig => {
                let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                b.tried_original = true;
                b.orig_refreshes = b.orig_refreshes.saturating_add(1);
                b.last_orig_probe_done = b.done();
                b.url = orig_url;
                continue;
            }
            Err(Fail::Refused(403)) if !retried_403 => {
                retried_403 = true;
                if rest_until(shared, Instant::now() + Duration::from_secs(2)) {
                    return Err(stop_early(shared));
                }
                continue;
            }
            Err(f @ Fail::Refused(_)) => return Err(Phase::Failed(f.to_string())),
            Err(Fail::Changed) | Err(Fail::RangeMismatch) => {
                if rest_until(shared, Instant::now() + Duration::from_secs(1)) {
                    return Err(stop_early(shared));
                }
                continue;
            }
            Err(Fail::Again(e, hint)) => {
                let (tries, retry_at) = {
                    let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                    let at = record_transient_error(&mut b, e.clone(), hint);
                    b.fruitless += 1;
                    (b.retries, at)
                };
                if tries_fallback(tries, fallback.is_some()) {
                    let to = fallback.take().unwrap_or_default();
                    let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                    b.tried_fallback = true;
                    b.url = to;
                    b.fruitless = 0;
                    b.retries = 0;
                    b.retry_at = None;
                    b.reconnecting = false;
                    continue;
                }
                if tries >= MAX_PROBE_RETRIES {
                    return Err(Phase::Failed(format!("could not reach the server after {tries} tries: {e}")));
                }
                if rest_until(shared, retry_at) {
                    return Err(stop_early(shared));
                }
            }
        }
    }
}

fn probe_or_stop(shared: &Shared, agent: &ureq::Agent, req: Request) -> Option<Result<net::Probe, Fail>> {
    let (tx, rx) = mpsc::channel();
    let agent = agent.clone();
    thread::spawn(move || {
        let _ = tx.send(net::probe(&agent, &req));
    });
    loop {
        match rx.recv_timeout(LOOK_EVERY) {
            Ok(looked) => return Some(looked),
            Err(mpsc::RecvTimeoutError::Timeout) if shared.stopped() => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Some(Err(Fail::Again("the first look at the file ended early".into(), None)));
            }
        }
    }
}

fn stop_early(shared: &Shared) -> Phase {
    let (target, awaiting) = {
        let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
        (b.target.clone(), b.awaiting_dir)
    };
    stop_phase(shared, if awaiting { None } else { target.as_deref() })
}

fn fmt_bytes(n: u64) -> String {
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

fn lead(shared: &Arc<Shared>, saved: Option<Saved>) -> Phase {
    let agent = net::agent();
    let run = shared.run.load(Ordering::SeqCst);
    let stopped = || shared.stopped();
    let mut current_saved = saved;
    let mut non_range_retries: u32 = 0;
    let mut reprobes: u32 = 0;
    let mut last_reprobe_done: u64 = 0;

    'attempt: loop {
        let mut probe = match probe_with_fallback(shared, &agent, gdrive_download_url) {
            Ok(p) => p,
            Err(phase) => return phase,
        };

        let (req, dir) = {
            let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            (b.req.clone(), b.dir.clone())
        };
        let mut same = current_saved.as_ref().is_some_and(|s| {
            probe.ranges && s.total == probe.total && (s.validator.is_none() || s.validator == probe.validator)
        });
        let name = match (&current_saved, &req.name) {
            (Some(s), _) if same && !s.name.is_empty() => names::safe(&s.name),
            (_, Some(n)) => names::safe(n),
            _ => names::safe(probe.name.as_deref().unwrap_or("download")),
        };
        let mut target = if same {
            dir.join(&name)
        } else {
            names::free_path(&dir, &name, |p| p.exists() || part_of(p).exists())
        };
        let mut saved_pieces = current_saved.as_ref().filter(|_| same).map(|s| s.pieces.clone());
        if same {
            if let Some(ref mut ps) = saved_pieces {
                if !validate_part_file(&target, ps) {
                    same = false;
                }
            } else {
                same = false;
            }
            if !same {
                target = names::free_path(&dir, &name, |p| p.exists() || part_of(p).exists());
            }
        }
        if !same
            && let Some(ref s) = current_saved
            && !s.name.is_empty()
        {
            remove_part(&dir.join(names::safe(&s.name)));
        }
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Phase::Failed(format!("{}: {e}", dir.display()));
        }
        if let Some(total) = probe.total {
            let existing = if same { std::fs::metadata(part_of(&target)).map(|m| m.len()).unwrap_or(0) } else { 0 };
            let needed = total.saturating_sub(existing);
            if let Some(free) = free_space(&dir)
                && needed > free
            {
                return Phase::Failed(format!(
                    "not enough disk space on {} (need {}, {} available)",
                    dir.display(),
                    fmt_bytes(needed),
                    fmt_bytes(free)
                ));
            }
        }
        let file = if same {
            match OpenOptions::new().create(true).write(true).truncate(false).open(part_of(&target)) {
                Ok(f) => Arc::new(f),
                Err(e) => return Phase::Failed(format!("{}: {e}", part_of(&target).display())),
            }
        } else {
            let mut claimed: Option<File> = None;
            for _ in 0..64 {
                match OpenOptions::new().create_new(true).write(true).open(part_of(&target)) {
                    Ok(f) => {
                        claimed = Some(f);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        target = names::free_path(&dir, &name, |p| p.exists() || part_of(p).exists());
                    }
                    Err(e) => return Phase::Failed(format!("{}: {e}", part_of(&target).display())),
                }
            }
            let Some(f) = claimed else {
                return Phase::Failed(format!("could not claim a free download filename for {name}"));
            };
            Arc::new(f)
        };
        if let Some(total) = probe.total.filter(|_| probe.ranges)
            && let Err(e) = file.set_len(total)
        {
            drop(file);
            remove_part(&target);
            return Phase::Failed(if e.raw_os_error() == Some(112) {
                "not enough disk space".into()
            } else {
                format!("{}: {e}", part_of(&target).display())
            });
        }
        let pieces = match (saved_pieces, probe.total) {
            (Some(ps), _) if same => ps,
            (_, Some(total)) if probe.ranges => pieces::plan(total, connections(&req)),
            _ => Vec::new(),
        };
        {
            let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            b.url = probe.url.clone();
            b.name = target.file_name().map(|n| n.to_string_lossy().into_owned());
            b.target = Some(target.clone());
            b.total = probe.total;
            b.ranges = probe.ranges;
            b.validator = probe.validator.clone();
            b.busy = vec![false; pieces.len()];
            b.pieces = pieces;
            b.streamed = 0;
            b.capped = false;
            b.fruitless = 0;
            b.fatal_error = None;
            b.need_reprobe = false;
            b.retries = 0;
            b.reconnecting = false;
            b.retry_at = None;
            b.last_error = None;
            b.phase = Phase::Running;
            shared.changed.notify_all();
        }

        // ---- no ranges: single stream
        if !probe.ranges {
            let mut at = 0u64;
            let mut stream_err: Option<String> = None;
            if probe.total != Some(0) {
                let Some(mut body) = probe.body else {
                    return Phase::Failed("the server sent no file".into());
                };
                shared.book.lock().unwrap_or_else(|e| e.into_inner()).workers = 1;
                let (tx, rx) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(0);
                let sh = shared.clone();
                thread::spawn(move || loop {
                    let global = sh.global.get_or_init(|| crate::Limit::new(0));
                    let mut buf = vec![0u8; net::read_size(BUF, global, &sh.limit)];
                    let got = body.read(&mut buf).map(|n| {
                        buf.truncate(n);
                        buf
                    });
                    let more = got.as_ref().is_ok_and(|b| !b.is_empty());
                    if tx.send(got).is_err() || !more {
                        break;
                    }
                });
                let mut meter = Meter::new();
                loop {
                    if stopped() {
                        drop(file);
                        remove_part(&target);
                        return stop_phase(shared, None);
                    }
                    let global = shared.global.get_or_init(|| crate::Limit::new(0));
                    let got = match rx.recv_timeout(LOOK_EVERY) {
                        Ok(got) => got,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => Err(std::io::ErrorKind::UnexpectedEof.into()),
                    };
                    match got {
                        Ok(buf) if buf.is_empty() => break,
                        Ok(buf) => {
                            if !global.charge(&shared.limit, buf.len(), stopped) {
                                continue;
                            }
                            if let Err(e) = write_at(&file, &buf, at) {
                                drop(file);
                                remove_part(&target);
                                return Phase::Failed(e.to_string());
                            }
                            at += buf.len() as u64;
                            let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                            b.streamed = at;
                            b.speed = meter.add(at);
                        }
                        Err(e) => {
                            stream_err = Some(e.to_string());
                            break;
                        }
                    }
                }
            }
            if stream_err.is_none() && probe.total.is_some_and(|t| t != at) {
                stream_err = Some("the file arrived shorter than the server said".into());
            }
            if let Some(e) = stream_err {
                drop(file);
                remove_part(&target);
                shared.book.lock().unwrap_or_else(|e| e.into_inner()).workers = 0;
                if non_range_retries < MAX_NON_RANGE_RETRIES {
                    non_range_retries += 1;
                    let retry_at = {
                        let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                        b.retries = non_range_retries;
                        b.reconnecting = true;
                        b.last_error = Some(e.clone());
                        let at_t = Instant::now() + Duration::from_secs(backoff_secs(non_range_retries));
                        b.retry_at = Some(at_t);
                        at_t
                    };
                    if rest_until(shared, retry_at) {
                        return stop_phase(shared, Some(&target));
                    }
                    current_saved = None;
                    continue 'attempt;
                }
                return Phase::Failed(format!("the connection was lost, and this server cannot go on from where it was: {e}"));
            }
            return finish(shared, file, &target, false);
        }

        // ---- ranges: reuse initial 206 stream for worker 0 on fresh download
        let mut initial = if !same { probe.body.take() } else { None };
        drop(probe.body);

        let count = shared.book.lock().unwrap_or_else(|e| e.into_inner()).pieces.len();
        let mut grower = (req.connections == 0).then(Grower::new);
        let first = if grower.is_some() { START_CONNECTIONS } else { connections(&req) };
        let n = first.min(count.max(1));
        let claimed_zero = {
            let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            b.workers = n;
            if initial.is_some() && !b.pieces.is_empty() && b.pieces[0].next() == 0 {
                b.busy[0] = true;
                true
            } else {
                false
            }
        };
        let mut handles = Vec::with_capacity(n);
        for i in 0..n {
            let (shared, file, agent) = (shared.clone(), file.clone(), agent.clone());
            let stream = if i == 0 && claimed_zero {
                initial.take().map(|r| (0usize, r))
            } else {
                None
            };
            handles.push(thread::spawn(move || work(&shared, run, &file, &agent, stream)));
        }
        let mut meter = Meter::new();
        let mut saved_at = Instant::now();
        let mut last_sync_at = Instant::now();
        let mut last_saved_done: u64 = u64::MAX;
        let mut saved_reconnecting = false;
        let mut stopped_at: Option<Instant> = None;
        loop {
            let need_save_time = saved_at.elapsed() >= Duration::from_secs(2);
            let (finished, done, saved, speed, workers, left, capped, reconnecting, need_reprobe, has_fatal) = {
                let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                let (mut b, _) = shared.changed.wait_timeout(b, Duration::from_millis(250)).unwrap_or_else(|e| e.into_inner());
                let done = b.done();
                b.speed = meter.add(done);
                let left = b.total.map_or(0, |t| t.saturating_sub(done));
                let entered_rec = b.reconnecting && !saved_reconnecting;
                let saved = if (need_save_time && done != last_saved_done) || entered_rec {
                    b.saved()
                } else {
                    None
                };
                (
                    b.workers == 0 || b.pieces.iter().all(Piece::finished),
                    done,
                    saved,
                    b.speed,
                    b.workers,
                    left,
                    b.capped,
                    b.reconnecting,
                    b.need_reprobe,
                    b.fatal_error.is_some(),
                )
            };
            if let Some(g) = grower.as_mut()
                && !finished
                && !stopped()
                && !capped
                && !reconnecting
                && !need_reprobe
                && !has_fatal
                && g.wants_one_more(Instant::now(), speed, workers, left)
            {
                let (sh, file, agent) = (shared.clone(), file.clone(), agent.clone());
                shared.book.lock().unwrap_or_else(|e| e.into_inner()).workers += 1;
                handles.push(thread::spawn(move || work(&sh, run, &file, &agent, None)));
            }
            let entered_reconnect = reconnecting && !saved_reconnecting;
            if let Some(s) = saved {
                if entered_reconnect || last_sync_at.elapsed() >= Duration::from_secs(10) {
                    sync_and_write_state(&file, &target, &s);
                    last_sync_at = Instant::now();
                } else {
                    write_state(&target, &s);
                }
                last_saved_done = done;
                saved_reconnecting = reconnecting;
                saved_at = Instant::now();
            } else if !reconnecting {
                saved_reconnecting = false;
            }
            if finished {
                break;
            }
            if stopped() && stopped_at.get_or_insert_with(Instant::now).elapsed() >= LEAVE_AFTER {
                shared.leave_run();
                handles.clear();
                break;
            }
        }
        for h in handles {
            let _ = h.join();
        }
        let (finished, fatal_error, last_error, need_reprobe, saved, url, orig_url, tried_original, tried_fallback, done_now) = {
            let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            (
                b.pieces.iter().all(Piece::finished),
                b.fatal_error.clone(),
                b.last_error.clone(),
                b.need_reprobe,
                b.saved(),
                b.url.clone(),
                b.original_url.clone(),
                b.tried_original,
                b.tried_fallback,
                b.done(),
            )
        };
        if finished {
            return finish(shared, file, &target, true);
        }
        if let Some(s) = &saved {
            sync_and_write_state(&file, &target, s);
        }
        drop(file);
        if stopped() {
            return stop_phase(shared, Some(&target));
        }
        if need_reprobe {
            if done_now > last_reprobe_done {
                reprobes = 0;
                last_reprobe_done = done_now;
            }
            reprobes = reprobes.saturating_add(1);
            if reprobes > MAX_REPROBES {
                return Phase::Failed(last_error.unwrap_or_else(|| "the server kept rejecting the byte range".into()));
            }
            current_saved = saved;
            {
                let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                b.need_reprobe = false;
                b.fatal_error = None;
            }
            if rest_until(shared, Instant::now() + Duration::from_secs(1)) {
                return stop_phase(shared, Some(&target));
            }
            continue 'attempt;
        }
        if done_now > last_reprobe_done {
            reprobes = 0;
            last_reprobe_done = done_now;
        }
        if let Some(fatal) = fatal_error {
            match fatal {
                Fatal::Hard(err) => return Phase::Failed(err),
                Fatal::Refused(err) => {
                    if req.fallback_url.is_some() && !tried_fallback {
                        current_saved = saved;
                        let to = req.fallback_url.clone().unwrap_or_default();
                        let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                        b.tried_fallback = true;
                        b.url = to;
                        b.fatal_error = None;
                        continue 'attempt;
                    }
                    let can_refresh_orig = {
                        let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                        url != orig_url
                            && (!tried_original
                                || (b.orig_refreshes < MAX_ORIG_REFRESHES
                                    && done_now.saturating_sub(b.last_orig_probe_done) >= ORIG_REFRESH_PROGRESS_BYTES))
                    };
                    if can_refresh_orig {
                        current_saved = saved;
                        let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
                        b.tried_original = true;
                        b.orig_refreshes = b.orig_refreshes.saturating_add(1);
                        b.last_orig_probe_done = done_now;
                        b.url = orig_url;
                        b.fatal_error = None;
                        continue 'attempt;
                    }
                    return Phase::Failed(err);
                }
            }
        }
        current_saved = saved;
        let retry_at = {
            let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            record_transient_error(&mut b, last_error.unwrap_or_else(|| "the download stopped".into()), None)
        };
        if rest_until(shared, retry_at) {
            return stop_phase(shared, Some(&target));
        }
    }
}

fn stop_phase(shared: &Shared, target: Option<&Path>) -> Phase {
    if shared.cancel.load(Ordering::SeqCst) {
        if let Some(t) = target {
            remove_part(t);
        }
        Phase::Cancelled
    } else {
        Phase::Paused
    }
}

fn rest_until(shared: &Shared, until: Instant) -> bool {
    let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if shared.cancel.load(Ordering::SeqCst)
            || shared.pause.load(Ordering::SeqCst)
            || b.fatal_error.is_some()
            || b.need_reprobe
        {
            return true;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let (guard, _) = shared
            .changed
            .wait_timeout(b, left.min(Duration::from_millis(100)))
            .unwrap_or_else(|e| e.into_inner());
        b = guard;
    }
}

fn finish(shared: &Shared, file: Arc<File>, target: &Path, ranged: bool) -> Phase {
    let stopped = || shared.stopped();
    let _ = file.sync_all();
    drop(file);
    let (sha256, final_url, referer, incognito) = {
        let b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
        (b.req.sha256.clone(), b.url.clone(), b.req.referer.clone(), b.req.incognito)
    };
    if let Some(want) = &sha256 {
        match crate::check::sha256_of_cancellable(&part_of(target), &stopped) {
            Ok(None) => {
                if !ranged {
                    remove_part(target);
                }
                return stop_phase(shared, Some(target));
            }
            Ok(Some(got)) if got.eq_ignore_ascii_case(want.trim()) => {}
            Ok(Some(got)) => {
                remove_part(target);
                return Phase::Failed(format!("the file arrived different from the expected one (SHA-256 {got}, expected {want})"));
            }
            Err(e) => return Phase::Failed(e.to_string()),
        }
    }
    if stopped() {
        if !ranged {
            remove_part(target);
        }
        return stop_phase(shared, Some(target));
    }
    let to = if target.exists() {
        let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
        names::free_path(target.parent().unwrap_or(Path::new("")), &name, |p| p.exists())
    } else {
        target.to_path_buf()
    };
    let part = part_of(target);
    if incognito {
        crate::check::mark_of_the_web_anonymous(&part);
    } else {
        crate::check::mark_of_the_web(&part, &final_url, referer.as_deref());
    }
    let mut last_err = None;
    for attempt in 0..5u64 {
        match std::fs::rename(&part, &to) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) if attempt < 4 && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32))) => {
                thread::sleep(Duration::from_millis(80 * (attempt + 1)));
                last_err = Some(e);
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    match last_err {
        None => {
            let _ = std::fs::remove_file(state_of(target));
            let _ = std::fs::remove_file(legacy_state_of(target));
            let mut b = shared.book.lock().unwrap_or_else(|e| e.into_inner());
            b.name = to.file_name().map(|n| n.to_string_lossy().into_owned());
            b.target = Some(to.clone());
            Phase::Done(to)
        }
        Some(e) => Phase::Failed(format!("{}: {e}", to.display())),
    }
}

fn work(shared: &Arc<Shared>, run: u64, file: &File, agent: &ureq::Agent, initial_claim: Option<(usize, ureq::BodyReader<'static>)>) {
    let stopped = || shared.stopped() || shared.run.load(Ordering::SeqCst) != run;
    let mut buf = vec![0u8; BUF];
    let (mut claimed_ix, mut initial) = match initial_claim {
        Some((ix, r)) => (Some(ix), Some(r)),
        None => (None, None),
    };
    let mut initial_at: u64 = 0;
    let mut counted = true;
    'pieces: loop {
        if stopped() {
            if let Some(ix) = claimed_ix.take()
                && let Some(mut b) = shared.book_of(run)
            {
                b.busy[ix] = false;
                shared.changed.notify_all();
            }
            break;
        }
        let (ix, req_snap, url, validator, from, to) = {
            let Some(mut b) = shared.book_of(run) else { return };
            if b.fruitless >= MAX_FRUITLESS || b.fatal_error.is_some() || b.need_reprobe {
                if let Some(ix) = claimed_ix.take() {
                    b.busy[ix] = false;
                    shared.changed.notify_all();
                }
                break;
            }
            let ix = if let Some(ix) = claimed_ix.take() {
                ix
            } else {
                let free = if initial.is_some() {
                    (0..b.pieces.len())
                        .find(|&i| !b.busy[i] && !b.pieces[i].finished() && b.pieces[i].next() == initial_at)
                        .or_else(|| (0..b.pieces.len()).find(|&i| !b.busy[i] && !b.pieces[i].finished()))
                } else {
                    (0..b.pieces.len()).rfind(|&i| !b.busy[i] && !b.pieces[i].finished())
                };
                match free {
                    Some(i) => {
                        b.busy[i] = true;
                        i
                    }
                    None => match pieces::split_biggest(&mut b.pieces) {
                        Some(i) => {
                            b.busy.push(true);
                            i
                        }
                        None => break,
                    },
                }
            };
            (ix, b.req.clone(), b.url.clone(), b.validator.clone(), b.pieces[ix].next(), b.pieces[ix].end)
        };
        let release = || {
            let Some(mut b) = shared.book_of(run) else { return };
            b.busy[ix] = false;
            shared.changed.notify_all();
        };
        let use_initial = initial.is_some() && from == initial_at;
        let mut fetched = if use_initial {
            None
        } else {
            initial = None;
            match net::fetch(agent, &url, &net::for_url(&req_snap, &url), from, to, validator.as_deref()) {
                Ok(r) => Some(r),
                Err(Fail::Blocked(msg)) => {
                    let Some(mut b) = shared.book_of(run) else { return };
                    b.last_error = Some(msg.clone());
                    b.fatal_error = Some(Fatal::Hard(msg));
                    b.busy[ix] = false;
                    shared.changed.notify_all();
                    break 'pieces;
                }
                Err(Fail::Changed) | Err(Fail::RangeMismatch) => {
                    let Some(mut b) = shared.book_of(run) else { return };
                    b.need_reprobe = true;
                    b.busy[ix] = false;
                    shared.changed.notify_all();
                    break 'pieces;
                }
                Err(f) => {
                    let throttle = matches!(f, Fail::Refused(403)) || matches!(f, Fail::Again(ref e, _) if e.contains("429"));
                    let (shed, fatal, retry_at) = {
                        let Some(mut b) = shared.book_of(run) else { return };
                        if throttle && b.workers > 1 {
                            b.capped = true;
                            b.workers -= 1;
                            (true, false, None)
                        } else if matches!(f, Fail::Refused(_)) && !throttle {
                            let msg = f.to_string();
                            b.last_error = Some(msg.clone());
                            b.fatal_error = Some(Fatal::Refused(msg));
                            (false, true, None)
                        } else {
                            let hint = match &f {
                                Fail::Again(_, h) => *h,
                                _ => None,
                            };
                            let at = record_transient_error(&mut b, f.to_string(), hint);
                            b.fruitless += 1;
                            (false, false, Some(at))
                        }
                    };
                    release();
                    if shed {
                        counted = false;
                        break 'pieces;
                    }
                    if fatal {
                        break 'pieces;
                    }
                    if let Some(at) = retry_at {
                        let cur_fruitless = shared.book_of(run).map_or(MAX_FRUITLESS, |b| b.fruitless);
                        if cur_fruitless >= MAX_FRUITLESS || rest_until(shared, at) {
                            break;
                        }
                    }
                    continue;
                }
            }
        };
        loop {
            if stopped() {
                release();
                break 'pieces;
            }
            let (at, end) = {
                let Some(b) = shared.book_of(run) else { return };
                if b.fatal_error.is_some() || b.need_reprobe {
                    break;
                }
                (b.pieces[ix].next(), b.pieces[ix].end)
            };
            if at >= end {
                break;
            }
            let room = usize::try_from(end - at).unwrap_or(usize::MAX).min(buf.len());
            let global = shared.global.get_or_init(|| crate::Limit::new(0));
            let room = net::read_size(room, global, &shared.limit);
            let read_res = if use_initial {
                initial.as_mut().unwrap().read(&mut buf[..room])
            } else {
                fetched.as_mut().unwrap().read(&mut buf[..room])
            };
            match read_res {
                Ok(0) => {
                    if use_initial {
                        initial = None;
                    }
                    break;
                }
                Ok(n) => {
                    if !global.charge(&shared.limit, n, stopped) {
                        continue;
                    }
                    if use_initial {
                        initial_at += n as u64;
                    }
                    let written = {
                        let _writing = shared.writing.read().unwrap_or_else(|e| e.into_inner());
                        if shared.run.load(Ordering::SeqCst) != run {
                            return;
                        }
                        write_at(file, &buf[..n], at)
                    };
                    if let Err(e) = written {
                        let Some(mut b) = shared.book_of(run) else { return };
                        let msg = if e.raw_os_error() == Some(112) {
                            "not enough disk space".to_string()
                        } else {
                            e.to_string()
                        };
                        b.last_error = Some(msg.clone());
                        b.fatal_error = Some(Fatal::Hard(msg));
                        b.busy[ix] = false;
                        shared.changed.notify_all();
                        break 'pieces;
                    }
                    let Some(mut b) = shared.book_of(run) else { return };
                    let p = &mut b.pieces[ix];
                    p.done += (n as u64).min(p.end.saturating_sub(p.next()));
                    b.fruitless = 0;
                    b.retries = 0;
                    b.reconnecting = false;
                    b.retry_at = None;
                    b.last_error = None;
                }
                Err(e) => {
                    if use_initial {
                        initial = None;
                    }
                    let Some(mut b) = shared.book_of(run) else { return };
                    b.last_error = Some(e.to_string());
                    break;
                }
            }
        }
        release();
    }
    if counted {
        let Some(mut b) = shared.book_of(run) else { return };
        b.workers = b.workers.saturating_sub(1);
        shared.changed.notify_all();
    }
}

const START_CONNECTIONS: usize = 4;
const MOST_CONNECTIONS: usize = 16;
const GROW_EVERY: Duration = Duration::from_secs(3);
const GROW_GAIN: f64 = 1.10;
const GROW_LEFT_EACH: u64 = 4 * 1024 * 1024;

struct Grower {
    since: Option<Instant>,
    speed_before: u64,
    misses: u8,
}

impl Grower {
    fn new() -> Grower {
        Grower { since: None, speed_before: 0, misses: 0 }
    }

    fn wants_one_more(&mut self, now: Instant, speed: u64, workers: usize, left: u64) -> bool {
        let Some(since) = self.since else {
            self.since = Some(now);
            return false;
        };
        if self.misses >= 2 || now.duration_since(since) < GROW_EVERY || speed == 0 {
            return false;
        }
        if self.speed_before > 0 {
            if (speed as f64) < self.speed_before as f64 * GROW_GAIN {
                self.misses += 1;
            } else {
                self.misses = 0;
            }
            if self.misses >= 2 {
                return false;
            }
        }
        self.since = Some(now);
        if workers >= MOST_CONNECTIONS || left < GROW_LEFT_EACH * (workers as u64 + 1) {
            return false;
        }
        self.speed_before = speed;
        true
    }
}

struct Meter {
    samples: std::collections::VecDeque<(Instant, u64)>,
}

impl Meter {
    fn new() -> Meter {
        Meter { samples: std::collections::VecDeque::new() }
    }

    fn add(&mut self, total: u64) -> u64 {
        let now = Instant::now();
        self.samples.push_back((now, total));
        while self.samples.len() > 2 && now.duration_since(self.samples[0].0) > Duration::from_secs(4) {
            self.samples.pop_front();
        }
        let (t0, b0) = self.samples[0];
        let secs = now.duration_since(t0).as_secs_f64();
        if secs < 0.2 { 0 } else { (total.saturating_sub(b0) as f64 / secs) as u64 }
    }
}

#[cfg(test)]
mod grow_tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    #[test]
    fn an_address_that_never_answers_gives_way_to_the_browsers_own() {
        assert!(!super::tries_fallback(1, true), "one failure may be a lost packet");
        assert!(super::tries_fallback(2, true));
        assert!(super::tries_fallback(5, true));
        assert!(!super::tries_fallback(2, false), "nothing to turn to");
    }

    #[test]
    fn connections_are_added_while_they_make_it_faster() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut g = Grower::new();
        assert!(!g.wants_one_more(at(0), 0, 4, 500 * MB));
        assert!(!g.wants_one_more(at(1), 10 * MB, 4, 500 * MB));
        assert!(g.wants_one_more(at(3), 10 * MB, 4, 500 * MB));
        assert!(g.wants_one_more(at(6), 13 * MB, 5, 500 * MB));
        assert!(g.wants_one_more(at(9), 13 * MB, 6, 500 * MB));
        assert!(!g.wants_one_more(at(12), 13 * MB, 7, 500 * MB));
        assert!(!g.wants_one_more(at(30), 40 * MB, 7, 500 * MB));
    }

    #[test]
    fn no_more_than_the_most_nor_for_little_left() {
        let t0 = Instant::now();
        let mut g = Grower::new();
        g.wants_one_more(t0, 0, 16, 500 * MB);
        assert!(!g.wants_one_more(t0 + Duration::from_secs(3), 10 * MB, MOST_CONNECTIONS, 500 * MB));
        let mut g = Grower::new();
        g.wants_one_more(t0, 0, 4, 10 * MB);
        assert!(!g.wants_one_more(t0 + Duration::from_secs(3), 10 * MB, 4, 10 * MB));
    }

    #[test]
    fn replace_url_keeps_target_and_strips_cross_origin_cookie() {
        let d = Download::paused(Request {
            url: "https://old.example.com/a.zip".into(),
            dir: std::env::temp_dir(),
            cookie: Some("sid=secret".into()),
            referer: Some("https://old.example.com/page".into()),
            ..Default::default()
        });
        assert!(d.replace_url("https://new.cdn.example.net/fresh.zip".into()));
        assert_eq!(d.url(), "https://new.cdn.example.net/fresh.zip");
        assert_eq!(d.original_url(), "https://new.cdn.example.net/fresh.zip");
        let b = d.shared.book.lock().unwrap();
        assert_eq!(b.req.cookie, None);
        assert_eq!(b.req.referer, None);
    }
}

#[cfg(test)]
#[cfg(feature = "test-loopback")]
mod gdrive_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn rewrites_file_d_share_links() {
        let want = "https://drive.usercontent.google.com/download?id=1AbC_dEf-123&export=download&confirm=t";
        assert_eq!(gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123/view?usp=sharing").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123/view").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123/edit").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123/preview#top").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123/").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123").as_deref(), Some(want));
        assert_eq!(
            gdrive_download_url("https://drive.google.com/file/d/1AbC_dEf-123/view?usp=drive_link&resourcekey=0-xyz_12").as_deref(),
            Some("https://drive.usercontent.google.com/download?id=1AbC_dEf-123&export=download&confirm=t&resourcekey=0-xyz_12"),
        );
    }

    #[test]
    fn rewrites_open_share_links() {
        let want = "https://drive.usercontent.google.com/download?id=1AbC_dEf-123&export=download&confirm=t";
        assert_eq!(gdrive_download_url("https://drive.google.com/open?id=1AbC_dEf-123").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/open?usp=drive_fs&id=1AbC_dEf-123").as_deref(), Some(want));
    }

    #[test]
    fn rewrites_uc_share_links() {
        let want = "https://drive.usercontent.google.com/download?id=1AbC_dEf-123&export=download&confirm=t";
        assert_eq!(gdrive_download_url("https://drive.google.com/uc?id=1AbC_dEf-123").as_deref(), Some(want));
        assert_eq!(gdrive_download_url("https://drive.google.com/uc?id=1AbC_dEf-123&export=download").as_deref(), Some(want));
    }

    #[test]
    fn leaves_other_urls_untouched() {
        for url in [
            "https://example.com/file/d/123/view",
            "https://drive.google.com.evil.com/file/d/123/view",
            "https://user@drive.google.com/file/d/123/view",
            "https://drive.google.com/drive/folders/123",
            "http://drive.google.com/file/d/123/view",
        ] {
            assert_eq!(gdrive_download_url(url), None, "should not rewrite {url}");
        }
    }

    #[test]
    fn prepare_probe_keeps_pasted_url_as_fallback() {
        let orig = "https://drive.google.com/file/d/1AbC/view?usp=sharing";
        let (first, fb) = prepare_probe(orig, None, gdrive_download_url);
        assert_eq!(first, "https://drive.usercontent.google.com/download?id=1AbC&export=download&confirm=t");
        assert_eq!(fb.as_deref(), Some(orig));
    }

    fn serve_routes(routes: Vec<(&'static str, u16, &'static [u8])>) -> (u16, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = seen.clone();
        let handle = thread::spawn(move || {
            let mut count = 0usize;
            while count < 4 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                seen_bg.lock().unwrap().push(path.clone());
                let (status, body) = routes.iter().find(|(p, _, _)| *p == path).map(|(_, s, b)| (*s, *b)).unwrap_or((404, b""));
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(body);
                count += 1;
                if status == 200 {
                    break;
                }
            }
        });
        (port, seen, handle)
    }

    #[test]
    fn refused_rewritten_url_falls_back_to_original_once() {
        let (port, seen, handle) = serve_routes(vec![("/direct", 403, b""), ("/orig", 200, b"ok")]);
        let orig = format!("http://127.0.0.1:{port}/orig");
        let direct = format!("http://127.0.0.1:{port}/direct");
        let shared = Arc::new(Shared::new(Request { url: orig.clone(), ..Default::default() }));
        let agent = net::agent();
        let direct_for_closure = direct.clone();
        let probe = probe_with_fallback(&shared, &agent, move |u| (u == orig).then(|| direct_for_closure.clone())).unwrap();
        assert_eq!(probe.url, format!("http://127.0.0.1:{port}/orig"));
        handle.join().unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["/direct", "/orig"]);
    }

    #[test]
    fn refused_rewritten_and_original_url_fails_without_looping() {
        let (port, seen, handle) = serve_routes(vec![("/direct", 403, b""), ("/orig", 404, b"")]);
        let orig = format!("http://127.0.0.1:{port}/orig");
        let direct = format!("http://127.0.0.1:{port}/direct");
        let shared = Arc::new(Shared::new(Request { url: orig.clone(), ..Default::default() }));
        let agent = net::agent();
        let direct_for_closure = direct.clone();
        let err = probe_with_fallback(&shared, &agent, move |u| (u == orig).then(|| direct_for_closure.clone())).err().unwrap();
        assert!(matches!(err, Phase::Failed(ref msg) if msg.contains("404")), "{err:?}");
        drop(handle);
        assert_eq!(*seen.lock().unwrap(), vec!["/direct", "/orig"]);
    }
}
