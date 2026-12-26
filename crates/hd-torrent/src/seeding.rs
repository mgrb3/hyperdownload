//! Seeding after a download: a torrent that has finished stays in the swarm and uploads (librqbit keeps a finished, running torrent
//! seeding; nothing stops it on completion) until a limit is reached, with aria2's meaning for the two options:
//!
//!   `seed-ratio`  seed until uploaded / downloaded reaches this (default 1.0; 0.0 means no ratio limit)
//!   `seed-time`   seed for this many minutes after the download finished (default: no time limit; 0 means do not seed at all)
//!
//! When both limits are in force, whichever is reached first ends the seeding. A torrent whose limit was reached is paused (it
//! then reads as complete) and stays paused after a restart, until the user starts it again, which gives it a fresh turn. The
//! ratio counts what this run of the program has uploaded: librqbit's counters start again with the program.
//!
//! The limits are the defaults set for the program (`aria2.changeGlobalOption`) unless a torrent has its own (`aria2.addUri`,
//! `aria2.addTorrent`, `aria2.changeOption`). They are kept in `seeding.json` in the data folder.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::{Engine, TorrentView};

/// How often the limits are looked at.
const TICK: Duration = Duration::from_secs(2);

/// The limits in force for a torrent.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    /// 0.0: no ratio limit
    pub ratio: f64,
    /// minutes; `None`: no time limit
    pub time_minutes: Option<f64>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { ratio: 1.0, time_minutes: None }
    }
}

/// What a download (or a change of the defaults) says about its limits; what it does not say stays as it was.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Overrides {
    pub ratio: Option<f64>,
    pub time_minutes: Option<f64>,
}

impl Overrides {
    /// From aria2-style options (`"seed-ratio": "1.5"`, `"seed-time": 30`).
    pub fn from_options(options: &Value) -> Result<Overrides, String> {
        let number = |key: &str| -> Result<Option<f64>, String> {
            let Some(v) = options.get(key) else { return Ok(None) };
            let n = match v {
                Value::String(s) => s.trim().parse::<f64>().ok(),
                Value::Number(n) => n.as_f64(),
                _ => None,
            };
            match n {
                Some(n) if n.is_finite() && n >= 0.0 => Ok(Some(n)),
                _ => Err(format!("{key} needs a number of 0 or more")),
            }
        };
        Ok(Overrides { ratio: number("seed-ratio")?, time_minutes: number("seed-time")? })
    }

    pub fn is_empty(&self) -> bool {
        self.ratio.is_none() && self.time_minutes.is_none()
    }

    /// `base` with what this says put over it.
    pub fn over(&self, base: Limits) -> Limits {
        Limits { ratio: self.ratio.unwrap_or(base.ratio), time_minutes: self.time_minutes.or(base.time_minutes) }
    }

    fn merged(self, newer: Overrides) -> Overrides {
        Overrides { ratio: newer.ratio.or(self.ratio), time_minutes: newer.time_minutes.or(self.time_minutes) }
    }
}

/// Why seeding ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Ratio,
    Time,
}

/// Whether a seeding torrent has reached a limit: `uploaded` of `total` bytes so far, seeding for `seeding_for`.
pub fn reached(limits: &Limits, uploaded: u64, total: u64, seeding_for: Duration) -> Option<Reason> {
    if let Some(minutes) = limits.time_minutes {
        if minutes <= 0.0 || seeding_for.as_secs_f64() >= minutes * 60.0 {
            return Some(Reason::Time);
        }
    }
    if limits.ratio > 0.0 && total > 0 && uploaded as f64 >= limits.ratio * total as f64 {
        return Some(Reason::Ratio);
    }
    None
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    defaults: Limits,
    #[serde(default)]
    per: HashMap<String, Overrides>,
    #[serde(default)]
    stopped: HashSet<String>,
}

#[derive(Default)]
struct State {
    saved: Saved,
    /// Options given with an addition that is still becoming a torrent (by the addition's key).
    pending: HashMap<u64, Overrides>,
    /// Since when each torrent has been seeding in this run.
    since: HashMap<String, Instant>,
    /// Cumulative uploaded bytes at the moment the user resumed seeding for a fresh ratio turn.
    ratio_baseline: HashMap<String, u64>,
    /// Monotonic counter incremented whenever a torrent is resumed so an in-flight `tick()` pause won't re-stop it.
    resume_epoch: HashMap<String, u64>,
}

pub struct Seeding {
    engine: Arc<Engine>,
    file: PathBuf,
    state: Mutex<State>,
}

impl Seeding {
    pub fn new(engine: Arc<Engine>, data_dir: &std::path::Path) -> Arc<Seeding> {
        let file = data_dir.join("seeding.json");
        let saved: Saved = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Arc::new(Seeding { engine, file, state: Mutex::new(State { saved, ..Default::default() }) })
    }

    /// Looks at the limits every couple of seconds for as long as the program runs.
    pub fn spawn(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(TICK).await;
                let Some(this) = weak.upgrade() else { break };
                this.tick().await;
            }
        });
    }

    fn save_bytes(&self, st: &State) -> Option<Vec<u8>> {
        serde_json::to_vec_pretty(&st.saved).ok()
    }

    fn write_bytes(file: PathBuf, bytes: Vec<u8>) {
        crate::history::write_atomic_sync(&file, &bytes, "seeding.json");
    }

    fn save(&self, st: &State) {
        if let Some(bytes) = self.save_bytes(st) {
            let file = self.file.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || Self::write_bytes(file, bytes));
            } else {
                Self::write_bytes(file, bytes);
            }
        }
    }

    /// The limits in force for a torrent.
    pub fn limits(&self, hash: &str) -> Limits {
        let st = self.state.lock().unwrap();
        st.saved.per.get(hash).copied().unwrap_or_default().over(st.saved.defaults)
    }

    /// The limits that torrents without their own are given.
    pub fn defaults(&self) -> Limits {
        self.state.lock().unwrap().saved.defaults
    }

    pub fn set_defaults(&self, o: Overrides) {
        let mut st = self.state.lock().unwrap();
        st.saved.defaults = o.over(st.saved.defaults);
        self.save(&st);
    }

    /// Clears the global `seed-time` limit (sets it back to unlimited / `None`).
    pub fn clear_default_time(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.saved.defaults.time_minutes.take().is_some() {
            self.save(&st);
        }
    }

    // A global time limit can be cleared. Per-torrent overrides remain intact.
    pub fn replace_defaults(&self, limits: Limits) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.saved.defaults == limits {
            return;
        }
        st.saved.defaults = limits;
        self.save(&st);
    }

    /// Gives one torrent limits of its own.
    pub fn set_for(&self, hash: &str, o: Overrides) {
        if o.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let merged = st.saved.per.get(hash).copied().unwrap_or_default().merged(o);
        st.saved.per.insert(hash.to_string(), merged);
        self.save(&st);
    }

    /// Options that came with an addition whose torrent is not known yet (a magnet link waiting for its metadata).
    pub fn note_pending(&self, key: u64, o: Overrides) {
        if !o.is_empty() {
            self.state.lock().unwrap().pending.insert(key, o);
        }
    }

    /// A torrent that was removed takes its limits with it.
    pub fn forget(&self, hash: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let changed = st.saved.per.remove(hash).is_some() | st.saved.stopped.remove(hash);
        st.since.remove(hash);
        st.ratio_baseline.remove(hash);
        if changed {
            self.save(&st);
        }
    }

    /// The user starts a torrent whose seeding had ended: it gets a fresh turn.
    pub fn resume(&self, hash: &str) {
        let base_uploaded = self.engine.total_uploaded_for(hash);
        let bytes = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.since.remove(hash);
            st.ratio_baseline.insert(hash.to_string(), base_uploaded);
            let e = st.resume_epoch.entry(hash.to_string()).or_insert(0);
            *e = e.wrapping_add(1);
            if st.saved.stopped.remove(hash) {
                self.save_bytes(&st)
            } else {
                None
            }
        };
        if let Some(b) = bytes {
            let file = self.file.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || Self::write_bytes(file, b));
            } else {
                Self::write_bytes(file, b);
            }
        }
    }

    /// Whether a torrent is seeding now: finished, running, and not stopped by its limits.
    pub fn is_seeding(&self, v: &TorrentView) -> bool {
        v.state == "live" && v.finished && !self.state.lock().unwrap().saved.stopped.contains(&v.info_hash)
    }

    /// One look at every torrent: seeding starts its clock, a reached limit pauses the torrent.
    pub async fn tick(&self) {
        let views = self.engine.seeding_snapshots();
        let mut stop: Vec<(usize, String, u64)> = Vec::new();
        let mut dirty_bytes: Option<Vec<u8>> = None;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut dirty = false;
            let waiting = if st.pending.is_empty() {
                Vec::new()
            } else {
                self.engine.pending().into_iter().map(|p| p.key).collect()
            };
            let keys: Vec<u64> = st.pending.keys().copied().collect();
            for key in keys {
                if let Some(id) = self.engine.resolved(key) {
                    if let Some(v) = views.iter().find(|v| v.0 == id) {
                        if let Some(o) = st.pending.remove(&key) {
                            let merged = st.saved.per.get(&v.1).copied().unwrap_or_default().merged(o);
                            st.saved.per.insert(v.1.clone(), merged);
                            dirty = true;
                        }
                    }
                } else if !waiting.contains(&key) {
                    st.pending.remove(&key);
                }
            }
            let live_hashes: HashSet<&str> = views.iter().map(|v| v.1.as_str()).collect();
            st.since.retain(|h, _| live_hashes.contains(h.as_str()));
            st.ratio_baseline.retain(|h, _| live_hashes.contains(h.as_str()));
            st.resume_epoch.retain(|h, _| live_hashes.contains(h.as_str()));
            let per_before = st.saved.per.len();
            let stopped_before = st.saved.stopped.len();
            st.saved.per.retain(|h, _| live_hashes.contains(h.as_str()));
            st.saved.stopped.retain(|h| live_hashes.contains(h.as_str()));
            if st.saved.per.len() != per_before || st.saved.stopped.len() != stopped_before {
                dirty = true;
            }
            for &(id, ref hash, live, finished, uploaded, total_bytes) in &views {
                if live && finished {
                    let limits = st.saved.per.get(hash).copied().unwrap_or_default().over(st.saved.defaults);
                    let ep = st.resume_epoch.get(hash).copied().unwrap_or(0);
                    if st.saved.stopped.contains(hash) {
                        stop.push((id, hash.clone(), ep));
                        continue;
                    }
                    let since = *st.since.entry(hash.clone()).or_insert_with(Instant::now);
                    let baseline = st.ratio_baseline.get(hash).copied().unwrap_or(0);
                    let turn_uploaded = uploaded.saturating_sub(baseline);
                    if reached(&limits, turn_uploaded, total_bytes, since.elapsed()).is_some() {
                        stop.push((id, hash.clone(), ep));
                    }
                } else {
                    st.since.remove(hash);
                    st.ratio_baseline.remove(hash);
                    if !finished && st.saved.stopped.remove(hash) {
                        dirty = true;
                    }
                }
            }
            if dirty {
                dirty_bytes = self.save_bytes(&st);
            }
        }
        if let Some(bytes) = dirty_bytes {
            let file = self.file.clone();
            let _ = tokio::task::spawn_blocking(move || Self::write_bytes(file, bytes)).await;
        }
        for (id, hash, ep) in stop {
            if self.engine.pause_torrent(id).await.is_err() {
                continue;
            }
            let bytes = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.resume_epoch.get(&hash).copied().unwrap_or(0) != ep {
                    continue;
                }
                st.since.remove(&hash);
                if st.saved.stopped.insert(hash) {
                    self.save_bytes(&st)
                } else {
                    None
                }
            };
            if let Some(b) = bytes {
                let file = self.file.clone();
                let _ = tokio::task::spawn_blocking(move || Self::write_bytes(file, b)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn the_default_is_a_ratio_of_one_and_no_time_limit() {
        let l = Limits::default();
        assert_eq!(reached(&l, 99, 100, secs(100_000)), None);
        assert_eq!(reached(&l, 100, 100, secs(0)), Some(Reason::Ratio));
        assert_eq!(reached(&l, 250, 100, secs(0)), Some(Reason::Ratio));
    }

    #[test]
    fn a_ratio_of_zero_means_no_ratio_limit() {
        let l = Limits { ratio: 0.0, time_minutes: None };
        assert_eq!(reached(&l, u64::MAX, 100, secs(u32::MAX as u64)), None, "seeds for ever");
    }

    #[test]
    fn the_time_limit_counts_minutes_and_zero_means_no_seeding() {
        let l = Limits { ratio: 0.0, time_minutes: Some(30.0) };
        assert_eq!(reached(&l, 0, 100, secs(30 * 60 - 1)), None);
        assert_eq!(reached(&l, 0, 100, secs(30 * 60)), Some(Reason::Time));
        let none = Limits { ratio: 0.0, time_minutes: Some(0.0) };
        assert_eq!(reached(&none, 0, 100, secs(0)), Some(Reason::Time));
        // fractional minutes
        assert_eq!(reached(&Limits { ratio: 0.0, time_minutes: Some(0.5) }, 0, 1, secs(30)), Some(Reason::Time));
    }

    #[test]
    fn with_both_limits_the_first_one_reached_ends_it() {
        let l = Limits { ratio: 2.0, time_minutes: Some(60.0) };
        assert_eq!(reached(&l, 100, 100, secs(60)), None);
        assert_eq!(reached(&l, 200, 100, secs(60)), Some(Reason::Ratio));
        assert_eq!(reached(&l, 100, 100, secs(3600)), Some(Reason::Time));
        // a torrent of no size cannot reach a ratio
        assert_eq!(reached(&l, 5, 0, secs(1)), None);
    }

    #[test]
    fn options_are_read_as_aria2_gives_them() {
        let o = Overrides::from_options(&json!({ "seed-ratio": "1.5", "seed-time": 90, "dir": "x" })).unwrap();
        assert_eq!(o, Overrides { ratio: Some(1.5), time_minutes: Some(90.0) });
        assert!(Overrides::from_options(&json!({})).unwrap().is_empty());
        assert!(Overrides::from_options(&json!({ "seed-ratio": "lots" })).is_err());
        assert!(Overrides::from_options(&json!({ "seed-time": "-1" })).is_err());
        assert!(Overrides::from_options(&json!({ "seed-ratio": "NaN" })).is_err());
    }

    #[test]
    fn what_a_download_says_goes_over_the_defaults_and_the_rest_stays() {
        let defaults = Limits { ratio: 1.0, time_minutes: None };
        let own = Overrides { ratio: None, time_minutes: Some(10.0) };
        assert_eq!(own.over(defaults), Limits { ratio: 1.0, time_minutes: Some(10.0) });
        let later = own.merged(Overrides { ratio: Some(3.0), time_minutes: None });
        assert_eq!(later, Overrides { ratio: Some(3.0), time_minutes: Some(10.0) });
    }
}
