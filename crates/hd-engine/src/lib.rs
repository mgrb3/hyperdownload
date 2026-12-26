//! HyperDownload's engine: a file fetched over HTTP or HTTPS through several connections at once (byte ranges), paused and continued,
//! and continued after a restart from what is kept beside it.
//!
//! A download is a [`Download`]: started with a [`Request`], it runs on threads of its own; [`Download::status`] says where it is, and
//! [`Download::pause`], [`Download::resume`] and [`Download::cancel`] steer it. While it runs the file is `<name>.hdpart` with
//! `<name>.hdpart.json` beside it ([`pieces::Saved`]); finished, it gets its name.

pub mod check;
pub mod names;
pub mod pieces;
pub mod proxy;
mod job;
mod limit;
mod net;

pub use limit::Limit;
pub use job::{Download, Phase, Segment, Status, find_state_of, part_of, state_of};
pub use net::{is_blocked_ip, is_blocked_url, is_blocked_url_resolved};
pub use proxy::{ProxyConfig, ProxyMode, proxy, set_proxy, test_proxy};

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

/// What to fetch and where to.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub url: String,
    /// The folder the file goes into.
    pub dir: PathBuf,
    /// A name chosen by the caller; else the server's or the URL's.
    pub name: Option<String>,
    /// Sent as they are (a browser hands over the page and the site's cookies, without which some downloads are refused).
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    /// Connections at once (at most); 0 is the default ([`DEFAULT_CONNECTIONS`]).
    pub connections: usize,
    /// Where the browser's own download had got to (after its redirects): tried once when the server refuses `url`.
    pub fallback_url: Option<String>,
    /// The file's SHA-256 when the caller knows it (aria2's `checksum=sha-256=…`): a file that differs fails.
    pub sha256: Option<String>,
    /// The original pre-redirect URL, when resuming from a post-redirect URL saved across restarts.
    pub original_url: Option<String>,
    /// True for private/incognito browser downloads: never persist URLs, cookies, or `.hdpart.json` to disk.
    pub incognito: bool,
}

pub const DEFAULT_CONNECTIONS: usize = 8;

/// The extension of the unfinished file.
pub const PART_EXT: &str = "hdpart";

/// Optional folder where `.hdpart.json` state files are kept instead of beside downloads in the user's folder.
static STATE_DIR: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));

/// Directs `.hdpart.json` state files into `dir` so the user's Downloads folder stays clean.
pub fn set_state_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut g) = STATE_DIR.lock() {
        *g = Some(dir);
    }
}

/// The configured state folder for `.hdpart.json` files, if any.
pub fn state_dir() -> Option<PathBuf> {
    STATE_DIR.lock().ok()?.clone()
}
