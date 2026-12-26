const DEFAULTS = { enabled: true, contextMenu: true, minMb: 1, excluded: [], skipPrivate: true, skipExts: [] };
const $ = (id) => document.getElementById(id);

function save(patch) {
  chrome.storage.sync
    .set(patch)
    .then(() => {
      $("saveErr").textContent = "";
    })
    .catch((e) => {
      $("saveErr").textContent = `Could not save settings: ${e && e.message ? e.message : e}`;
    });
}

function fmtSpeed(bps) {
  if (!bps || bps <= 0) return "";
  if (bps >= 1024 * 1024) return `${(bps / (1024 * 1024)).toFixed(1)} MB/s`;
  if (bps >= 1024) return `${Math.round(bps / 1024)} KB/s`;
  return `${bps} B/s`;
}

function fmtBytes(n) {
  if (!n || n <= 0) return "0 B";
  if (n >= 1024 * 1024 * 1024) return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  if (n >= 1024) return `${Math.round(n / 1024)} KB`;
  return `${n} B`;
}

function fmtEta(secs) {
  if (typeof secs !== "number" || !isFinite(secs) || secs <= 0) return "";
  const s = Math.round(secs);
  if (s >= 3600) return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
  if (s >= 60) return `${Math.floor(s / 60)}m ${s % 60}s`;
  return `${s}s`;
}

function renderLog(log) {
  const box = $("log");
  box.textContent = "";
  if (!log.length) {
    box.textContent = "Nothing yet.";
    return;
  }
  for (const e of log) {
    const row = document.createElement("div");
    if (e.taken === true || String(e.what).startsWith("taken") || String(e.what).startsWith("auto-resumed")) row.className = "taken";
    row.title = `${e.name}\n${e.site}\n${e.what}\n${new Date(e.at).toLocaleString()}`;
    row.append(`${e.name} `);
    const what = document.createElement("span");
    what.textContent = e.what;
    row.append(what);
    box.append(row);
  }
}

const liveRows = new Map();

function setLiveErr(msg) {
  const errEl = $("liveErr");
  if (!errEl) return;
  if (msg) {
    errEl.textContent = msg;
    errEl.hidden = false;
  } else {
    errEl.textContent = "";
    errEl.hidden = true;
  }
}

function sendControl(action, gid, btn, extra) {
  if (btn) btn.disabled = true;
  setLiveErr("");
  chrome.runtime
    .sendMessage(Object.assign({ control: true, action, gid }, extra || {}))
    .then((res) => {
      if (!res || !res.ok) {
        setLiveErr((res && res.error) || "Action failed");
      }
      refreshStatus();
    })
    .catch((e) => {
      setLiveErr(String((e && e.message) || e || "Action failed"));
    })
    .finally(() => {
      if (btn) btn.disabled = false;
    });
}

let turtleOn = false;
function renderTurtle(t) {
  const btn = $("turtleBtn");
  if (!btn) return;
  if (!t || typeof t.enabled !== "boolean") {
    btn.hidden = true;
    return;
  }
  turtleOn = !!t.enabled;
  btn.hidden = false;
  btn.classList.toggle("turtle-on", turtleOn);
  const dl = fmtSpeed(t.downloadLimit);
  btn.textContent = turtleOn ? "Turtle ON" : "Turtle";
  btn.title = turtleOn
    ? `Turtle mode ON${dl ? ` (${dl})` : ""} — click for full speed`
    : `Turtle mode OFF — click to cap speed${dl ? ` at ${dl}` : ""}`;
}

function createLiveRow(gid) {
  const wrap = document.createElement("div");
  wrap.className = "live-item";
  wrap.dataset.gid = gid;

  const top = document.createElement("div");
  top.className = "live-top";

  const name = document.createElement("span");
  name.className = "live-name";

  const meta = document.createElement("span");
  meta.className = "live-meta";

  const primaryBtn = document.createElement("button");
  primaryBtn.type = "button";

  const dismissBtn = document.createElement("button");
  dismissBtn.type = "button";
  dismissBtn.textContent = "×";
  dismissBtn.title = "Dismiss";

  top.append(name, meta, primaryBtn, dismissBtn);

  const bar = document.createElement("div");
  bar.className = "bar";
  const fill = document.createElement("div");
  bar.append(fill);

  const errLine = document.createElement("div");
  errLine.className = "live-meta";

  wrap.append(top, bar, errLine);

  const entry = { wrap, name, meta, primaryBtn, dismissBtn, fill, errLine, primaryAction: "pause", gid };
  primaryBtn.addEventListener("click", () => sendControl(entry.primaryAction, entry.gid, primaryBtn));
  dismissBtn.addEventListener("click", () => sendControl("dismiss", entry.gid, dismissBtn));
  return entry;
}

function renderStatus(r) {
  const el = $("state");
  if (!r || !r.ok) {
    el.textContent = "Not connected: install HyperDownload in rustyfiles (Settings › Add-ons)";
    el.className = "state bad";
    renderTurtle(null);
    $("liveSection").hidden = true;
    liveRows.clear();
    $("liveList").textContent = "";
    return;
  }
  renderTurtle(r.running ? r.turtle : null);
  const suffix = r.running ? ` · ${r.active || 0} active` : " · idle";
  el.textContent = `Connected · HyperDownload ${r.version || ""}${suffix}`.trim();
  el.className = "state ok";

  const items = Array.isArray(r.items) ? r.items : [];
  if (!r.running || !items.length) {
    $("liveSection").hidden = true;
    liveRows.clear();
    $("liveList").textContent = "";
    setLiveErr("");
    return;
  }
  $("liveSection").hidden = false;
  const speed = fmtSpeed(r.speed);
  const queued = items.filter((it) => !it.ended && it.status !== "error").length;
  const failedCount = items.filter((it) => it.status === "error").length;
  const runningCount = typeof r.runningCount === "number" ? r.runningCount : items.filter((it) => it.status === "active").length;
  const pausedCount = typeof r.pausedCount === "number" ? r.pausedCount : items.filter((it) => it.status === "paused").length;
  if (speed) {
    $("liveSummary").textContent = `${r.active} active · ${speed}`;
  } else if ((r.active || 0) > 0) {
    $("liveSummary").textContent = `${r.active} active`;
  } else if (queued > 0) {
    $("liveSummary").textContent = `${queued} in queue`;
  } else {
    $("liveSummary").textContent = `${failedCount} failed`;
  }
  $("pauseAll").hidden = runningCount === 0;
  $("resumeAll").hidden = pausedCount === 0;
  const moreEl = $("liveMore");
  if (moreEl) {
    const extra = typeof r.totalItems === "number" ? r.totalItems - items.length : 0;
    if (extra > 0) {
      moreEl.textContent = `+${extra} more in HyperDownload`;
      moreEl.hidden = false;
    } else {
      moreEl.textContent = "";
      moreEl.hidden = true;
    }
  }

  const list = $("liveList");
  const seen = new Set();
  for (const it of items) {
    const key = String(it.gid || "");
    seen.add(key);
    let entry = liveRows.get(key);
    if (!entry) {
      entry = createLiveRow(key);
      liveRows.set(key, entry);
      list.append(entry.wrap);
    }

    const failed = it.status === "error";
    const ended = !!it.ended;
    const paused = it.status === "paused";
    const pct = it.total > 0 ? `${Math.min(100, Math.round((it.done / it.total) * 100))}%` : fmtBytes(it.done);
    const eta = fmtEta(it.eta);

    entry.name.textContent = it.name || "download";
    entry.name.title = it.name || "";

    if (failed) {
      entry.meta.textContent = `error · ${pct}`;
      entry.meta.title = it.error || "Download failed";
    } else if (paused) {
      entry.meta.textContent = `paused · ${pct}`;
      entry.meta.title = "";
    } else if (it.speed > 0) {
      entry.meta.textContent = eta ? `${pct} · ${fmtSpeed(it.speed)} · ${eta}` : `${pct} · ${fmtSpeed(it.speed)}`;
      entry.meta.title = "";
    } else {
      entry.meta.textContent = pct;
      entry.meta.title = "";
    }

    if ((failed && ended) || it.status === "waiting") {
      entry.primaryBtn.hidden = true;
    } else {
      entry.primaryBtn.hidden = false;
      entry.primaryBtn.textContent = failed ? "Retry" : paused ? "Resume" : "Pause";
      entry.primaryAction = failed || paused ? "resume" : "pause";
    }
    entry.dismissBtn.hidden = !failed;

    entry.fill.style.width = it.total > 0 ? `${Math.min(100, Math.round((it.done / it.total) * 100))}%` : "0%";

    if (failed && it.error) {
      entry.errLine.hidden = false;
      entry.errLine.textContent = it.error;
      entry.errLine.title = it.error;
    } else {
      entry.errLine.hidden = true;
      entry.errLine.textContent = "";
    }
  }
  for (const [key, entry] of liveRows) {
    if (!seen.has(key)) {
      entry.wrap.remove();
      liveRows.delete(key);
    }
  }
}

let statusInFlight = false;
let pendingRefresh = false;
function refreshStatus() {
  if (statusInFlight) {
    pendingRefresh = true;
    return;
  }
  statusInFlight = true;
  pendingRefresh = false;
  chrome.runtime
    .sendMessage({ status: true })
    .then(renderStatus)
    .catch(() => renderStatus(null))
    .finally(() => {
      statusInFlight = false;
      if (pendingRefresh) refreshStatus();
    });
}

function normalizeHostEntry(entry) {
  let d = String(entry || "").trim().toLowerCase();
  if (!d) return "";
  if (/^https?:\/\//.test(d)) {
    try {
      d = new URL(d).hostname.toLowerCase();
    } catch {
      return "";
    }
  } else {
    d = d.split(/[/?#]/)[0].split(":")[0];
  }
  return d.replace(/^\*\./, "").replace(/\.+$/, "");
}

function saveMinMb() {
  save({ minMb: Math.max(0, Number($("minMb").value) || 0) });
}
function saveSkipExts() {
  const skipExts = $("skipExts").value
    .split(/[,\s]+/)
    .map((x) => x.trim().toLowerCase().replace(/^\./, ""))
    .filter(Boolean);
  save({ skipExts });
}
function saveExcluded() {
  save({
    excluded: $("excluded").value.split(/\r?\n/).map((l) => l.trim()).filter(Boolean),
  });
}

const inputTimers = new Map();
const pendingSaves = new Map();
function debounceSave(key, fn) {
  const old = inputTimers.get(key);
  if (old) clearTimeout(old);
  pendingSaves.set(key, fn);
  inputTimers.set(
    key,
    setTimeout(() => {
      inputTimers.delete(key);
      pendingSaves.delete(key);
      fn();
    }, 200)
  );
}
function flushPendingSaves() {
  for (const [, t] of inputTimers) clearTimeout(t);
  inputTimers.clear();
  const fns = [...pendingSaves.values()];
  pendingSaves.clear();
  for (const fn of fns) fn();
}

chrome.storage.sync.get(DEFAULTS).then((s) => {
  $("enabled").checked = s.enabled;
  $("contextMenu").checked = s.contextMenu;
  $("skipPrivate").checked = !!s.skipPrivate;
  $("minMb").value = s.minMb;
  $("skipExts").value = (s.skipExts || []).join(", ");
  $("excluded").value = (s.excluded || []).join("\n");
});

$("enabled").addEventListener("change", (e) => save({ enabled: e.target.checked }));
$("contextMenu").addEventListener("change", (e) => save({ contextMenu: e.target.checked }));
$("skipPrivate").addEventListener("change", (e) => save({ skipPrivate: e.target.checked }));
$("minMb").addEventListener("change", saveMinMb);
$("minMb").addEventListener("input", () => debounceSave("minMb", saveMinMb));
$("skipExts").addEventListener("change", saveSkipExts);
$("skipExts").addEventListener("input", () => debounceSave("skipExts", saveSkipExts));
$("excluded").addEventListener("change", saveExcluded);
$("excluded").addEventListener("input", () => debounceSave("excluded", saveExcluded));

$("excludeSite").addEventListener("click", async () => {
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    const host = tab && tab.url && /^https?:/i.test(tab.url) ? new URL(tab.url).hostname.toLowerCase().replace(/\.+$/, "") : "";
    if (!host) {
      $("saveErr").textContent = "Open an http/https tab to exclude its site.";
      return;
    }
    const oldTimer = inputTimers.get("excluded");
    if (oldTimer) {
      clearTimeout(oldTimer);
      inputTimers.delete("excluded");
    }
    const excluded = $("excluded").value.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
    if (!excluded.some((s) => normalizeHostEntry(s) === host)) {
      excluded.push(host);
      $("excluded").value = excluded.join("\n");
      save({ excluded });
    }
  } catch (e) {
    $("saveErr").textContent = `Could not read current tab: ${e && e.message ? e.message : e}`;
  }
});

$("clearLog").addEventListener("click", () => {
  chrome.storage.local.set({ log: [] }).then(() => renderLog([]));
});

$("pauseAll").addEventListener("click", (e) => {
  sendControl("pauseAll", undefined, e.currentTarget);
});

$("resumeAll").addEventListener("click", (e) => {
  sendControl("resumeAll", undefined, e.currentTarget);
});

if (chrome.storage.onChanged) {
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && changes.log && Array.isArray(changes.log.newValue)) {
      renderLog(changes.log.newValue);
    }
    if (area === "sync") {
      if (changes.enabled) $("enabled").checked = !!changes.enabled.newValue;
      if (changes.contextMenu) $("contextMenu").checked = !!changes.contextMenu.newValue;
      if (changes.skipPrivate) $("skipPrivate").checked = !!changes.skipPrivate.newValue;
      if (changes.minMb && !inputTimers.has("minMb") && document.activeElement !== $("minMb")) {
        $("minMb").value = changes.minMb.newValue === undefined ? DEFAULTS.minMb : changes.minMb.newValue;
      }
      if (changes.skipExts && !inputTimers.has("skipExts") && document.activeElement !== $("skipExts")) {
        $("skipExts").value = (changes.skipExts.newValue || []).join(", ");
      }
      if (changes.excluded && !inputTimers.has("excluded") && document.activeElement !== $("excluded")) {
        $("excluded").value = (changes.excluded.newValue || []).join("\n");
      }
    }
  });
}

if ($("openApp")) {
  $("openApp").addEventListener("click", () => {
    chrome.runtime.sendMessage({ open: true }).catch(() => {});
  });
}
if ($("turtleBtn")) {
  $("turtleBtn").addEventListener("click", (e) => {
    const next = !turtleOn;
    renderTurtle({ enabled: next });
    sendControl("setTurtle", undefined, e.currentTarget, { enabled: next });
  });
}

async function checkHostPermissions() {
  const banner = $("permBanner");
  if (!banner || !chrome.permissions || typeof chrome.permissions.contains !== "function") return;
  try {
    const ok = await chrome.permissions.contains({ origins: ["http://*/*", "https://*/*"] });
    banner.hidden = !!ok;
  } catch {}
}
if ($("grantPerm")) {
  $("grantPerm").addEventListener("click", async () => {
    try {
      const ok = await chrome.permissions.request({ origins: ["http://*/*", "https://*/*"] });
      if ($("permBanner")) $("permBanner").hidden = !!ok;
    } catch {}
  });
}
checkHostPermissions();

chrome.storage.local.get({ log: [] }).then(({ log }) => renderLog(log));
refreshStatus();
let timer = null;
function startPolling() {
  if (timer) return;
  timer = setInterval(() => {
    if (!document.hidden) refreshStatus();
  }, 1500);
}
function stopPolling() {
  if (!timer) return;
  clearInterval(timer);
  timer = null;
}
if (!document.hidden) startPolling();
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    flushPendingSaves();
    stopPolling();
  } else {
    refreshStatus();
    startPolling();
  }
});
window.addEventListener("pagehide", () => {
  flushPendingSaves();
  stopPolling();
});
