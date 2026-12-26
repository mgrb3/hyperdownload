// HyperDownload's browser extension: a download the browser starts is handed to HyperDownload (the download manager of
// rustyfiles) through native messaging, with what the server may need to give it (the page it came from, the site's cookies, the
// browser's user agent, and the address the browser's own download had reached after redirects).
//
// THE BROWSER'S DOWNLOAD IS HELD, NOT CANCELLED, WHILE IT IS DECIDED. It is paused the moment it exists (`onCreated`), and the
// decision waits for `onDeterminingFilename`, where its real name and size are known and before the browser asks "Save as". Taken by
// HyperDownload, it is cancelled and leaves the browser's list; left to the browser, it is resumed where it was. So a download is
// never asked for twice by the browser (a one-time link stays good), a small file cannot slip through by finishing first, and the
// "Save as" window does not come up behind HyperDownload. (The way Chromium allows it; learnt from how other download managers'
// extensions do it, written here anew.)
//
// Firefox runs the same code (tools/pack_extension.py --firefox makes its package). It has no onDeterminingFilename, so there the
// download is decided right after it is created, still held meanwhile; a file that finished before it could be held stays with
// the browser.
//
// A right-click on a link, an image, a video or an audio file offers "Download with HyperDownload": the same hand-over as above, for
// an address the person picked by hand (the page it was on is its referrer, and the site's cookies go with it).
//
// The browser keeps the download when:
//   - the extension is switched off (its popup), or the site is in the list left to the browser,
//   - the link was clicked with Alt held (alt.js tells this script),
//   - the person right-clicked this very address and the download follows: "Save image as...", "Save link as..." and the like
//     (issue 12: the browser asks "Save as" for them, and a download taken here never gets that window),
//   - the file is known to be smaller than the size set in the popup,
//   - it is not http or https (blob:, data:, a file made by the page itself), or this extension started it,
//   - it answered a form that was posted (the server wants that form again, which HyperDownload cannot send),
//   - HyperDownload cannot be reached.

const HOST = "com.gelenmedya.hyperdownload";
const DEFAULTS = { enabled: true, contextMenu: true, minMb: 1, excluded: [], skipPrivate: true, skipExts: [] };

// Cached copy of sync settings so onCreated can check enabled without blocking on storage I/O.
let cachedEnabled = null;
let cachedSettings = null;
const changedDuringLoad = new Set();
const settingsReady = chrome.storage.sync
  .get(DEFAULTS)
  .then((s) => {
    const merged = Object.assign({}, DEFAULTS, s);
    if (cachedSettings) {
      for (const k of changedDuringLoad) merged[k] = cachedSettings[k];
    }
    cachedSettings = merged;
    cachedEnabled = !!cachedSettings.enabled;
  })
  .catch(() => {});

// Clear any stale OK/! badge left behind if the MV3 service worker suspended before its timeout fired.
try {
  if (chrome.action && chrome.action.setBadgeText) chrome.action.setBadgeText({ text: "" });
} catch {}

const ALT_TTL_MS = 10000;
let altState = { until: 0, url: "" };
function rememberAlt(url) {
  altState = {
    until: Date.now() + ALT_TTL_MS,
    url: typeof url === "string" ? url.split("#")[0] : "",
  };
  try {
    if (chrome.storage.session) chrome.storage.session.set({ altState });
  } catch {}
}
// addresses that answered a form post a moment ago (the downloads they bring stay with the browser)
const posted = new Map();
const POSTED_MS = 120000;

let postedLoaded = false;
let postedLoadPromise = null;
let postedSaveTimer = null;
let postedSaveChain = Promise.resolve();

function schedulePersistPosted() {
  if (postedSaveTimer) clearTimeout(postedSaveTimer);
  postedSaveTimer = setTimeout(() => {
    postedSaveTimer = null;
    persistPosted();
  }, 100);
}

function persistPosted() {
  postedSaveChain = postedSaveChain
    .then(async () => {
      if (!chrome.storage.session) return;
      const now = Date.now();
      const obj = {};
      for (const [k, v] of posted) {
        if (now - v < POSTED_MS) obj[k] = v;
        else posted.delete(k);
      }
      await chrome.storage.session.set({ posted: obj });
    })
    .catch(() => {});
  return postedSaveChain;
}

function loadPosted() {
  if (postedLoaded) return Promise.resolve();
  if (postedLoadPromise) return postedLoadPromise;
  postedLoadPromise = (async () => {
    try {
      if (!chrome.storage.session) return;
      const { posted: stored } = await chrome.storage.session.get({ posted: null });
      if (stored && typeof stored === "object") {
        const now = Date.now();
        for (const [k, v] of Object.entries(stored)) {
          if (typeof v === "number" && now - v < POSTED_MS && !posted.has(k)) {
            posted.set(k, v);
          }
        }
      }
    } catch {}
    postedLoaded = true;
  })();
  return postedLoadPromise;
}

// How each download was decided, by its id. A download is held in onCreated and decided in onDeterminingFilename, and the two do
// not come in a fixed order: when the hold landed AFTER the download had been given back to the browser, it stayed paused for
// good, with nothing left to resume it (issue 1: a download that "just freezes").
const settled = new Map();
function settle(id, how) {
  settled.set(id, how);
  if (settled.size > 200) settled.delete(settled.keys().next().value);
}

// The last decisions, for the popup: whether a download was taken, or which rule left it to the browser (issue 1: "HyperDownload
// catches nothing", and no way to see why short of opening the service worker's console). Kept on this computer only.
// Serialized so concurrent downloads cannot overwrite each other's log entries.
const LOG_MAX = 20;
let noteChain = Promise.resolve();
function note(item, what, taken = false) {
  if (item && item.incognito) return Promise.resolve();
  noteChain = noteChain
    .then(async () => {
      const { log } = await chrome.storage.local.get({ log: [] });
      const site = hostOf(item.finalUrl || item.url);
      const name = (item.filename || "").split(/[\\/]/).pop() || site || "download";
      log.unshift({ at: Date.now(), name, site, what, taken });
      await chrome.storage.local.set({ log: log.slice(0, LOG_MAX) });
    })
    .catch(() => {});
  return noteChain;
}

const DUPLICATE_MS = 10000;
let recent = [];
function reserve(...urls) {
  const now = Date.now();
  recent = recent.filter((r) => now - r.at < DUPLICATE_MS);
  const keys = urls.filter((u, i, a) => u && a.indexOf(u) === i);
  if (!keys.length) return { urls: [], at: now };
  if (recent.some((r) => r.urls.some((u) => keys.includes(u)))) return null;
  const held = { urls: keys, at: now };
  recent.push(held);
  return held;
}
function release(held) {
  recent = recent.filter((r) => r !== held);
}

chrome.runtime.onMessage.addListener((msg, sender, reply) => {
  if (msg && msg.alt) {
    rememberAlt(msg.url);
  }
  if (msg && Array.isArray(msg.picked)) rememberPicked(msg.picked);
  if (msg && msg.unpicked) rememberPicked([]);
  // Left-click on a magnet: link from content script (alt.js): forward with sourcePage so site URL category rules match.
  if (msg && msg.magnetClick && typeof msg.url === "string") {
    const fromTab = Boolean(sender && sender.id === chrome.runtime.id && sender.tab);
    if (!fromTab || !/^magnet:\?/i.test(msg.url)) {
      reply({ ok: false, fallback: true });
      return false;
    }
    const rawPage = (sender.tab && sender.tab.url) || msg.pageUrl || "";
    if (!/^https?:/i.test(rawPage)) {
      reply({ ok: false, fallback: true });
      return false;
    }
    (async () => {
      const s = await settings();
      const incognito = !!(sender.tab && sender.tab.incognito);
      if (!s.enabled || (s.skipPrivate && incognito) || excludedHost(hostOf(rawPage), s.excluded)) {
        reply({ ok: false, fallback: true });
        return;
      }
      let sourcePage;
      try {
        const pu = new URL(rawPage);
        sourcePage = `${pu.origin}${pu.pathname}`;
      } catch {}
      const tabId = sender.tab && sender.tab.id >= 0 ? sender.tab.id : -1;
      const held = reserve(msg.url);
      if (!held) {
        badge(tabId, "OK", "#1a7f37");
        reply({ ok: true });
        return;
      }
      const res = await send({ type: "add", url: msg.url, sourcePage, incognito });
      if (!res || !res.ok) {
        release(held);
        note(
          { url: msg.url, filename: labelFromUrl(msg.url), incognito },
          `not taken (magnet click): ${(res && res.error) || "no reply"}`
        );
        reply({ ok: false, fallback: true });
        return;
      }
      note(
        { url: msg.url, filename: labelFromUrl(msg.url), incognito },
        "taken by HyperDownload (magnet link)",
        true
      );
      badge(tabId, "OK", "#1a7f37");
      reply({ ok: true });
    })().catch(() => reply({ ok: false, fallback: true }));
    return true;
  }
  // Fail-closed: restrict privileged daemon queries/controls strictly to this extension's own pages (popup/options_ui).
  // Note: options_ui opened in a tab has sender.tab set, so validate by sender.id + extension URL prefix.
  const extBase = typeof chrome.runtime.getURL === "function" ? chrome.runtime.getURL("") : "";
  const fromExtensionPage = Boolean(
    sender &&
      sender.id === chrome.runtime.id &&
      typeof sender.url === "string" &&
      (!extBase || sender.url.startsWith(extBase))
  );
  if (!fromExtensionPage) return false;
  if (msg && msg.status) {
    sendViaPort({ type: "status" }).then(reply);
    return true;
  }
  if (msg && msg.control) {
    const payload = { type: "control", action: msg.action, gid: msg.gid };
    if (typeof msg.enabled === "boolean") payload.enabled = msg.enabled;
    sendViaPort(payload).then(reply);
    return true;
  }
  if (msg && msg.open) {
    sendViaPort({ type: "open" }).then(reply);
    return true;
  }
  return false;
});

chrome.webRequest.onBeforeRequest.addListener(
  (d) => {
    if (d.method !== "POST") return;
    // Skip incognito/private tabs so private URLs never leak into spanning `storage.session`.
    if (d.incognito) return;
    const key = d.url.split("#")[0].split("?")[0];
    loadPosted().then(() => {
      posted.delete(key);
      posted.set(key, Date.now());
      while (posted.size > 64) posted.delete(posted.keys().next().value);
      schedulePersistPosted();
    });
  },
  { urls: ["http://*/*", "https://*/*"], types: ["main_frame", "sub_frame"] }
);

// Issue 12: "Save image as..." / "Save link as..." made the browser ask "Save as", and with this extension on, no window came: the
// download was taken here (a picture of unknown size, or over the size set in the popup) and went to HyperDownload's folder.
// Chromium tells an extension nothing about it: the download's "ask where to save" flag (its target disposition) is not in the
// chrome.downloads API, and answering onDeterminingFilename with no suggestion leaves that flag alone (checked in
// download_target_determiner.cc: the prompt reason comes from the disposition before the extensions are asked, and an empty
// suggestion changes neither it nor the conflict action). So the best signal is the person's own right-click: alt.js sends the
// addresses under the pointer when the menu opens, and a download of one of them within a couple of minutes is left to the
// browser. The cost: choosing "Download with HyperDownload" never reaches here (no browser download), but a link right-clicked
// and then opened by another way within that time is also left to the browser; alt.js drops the note at the next left click.
// Kept in storage.session, as the worker may sleep while the menu is open.
const PICKED_MS = 120000;
let pickedMem = { urls: [], at: 0 };
async function rememberPicked(urls) {
  const safe = Array.isArray(urls) ? urls.filter((u) => typeof u === "string").slice(0, 4) : [];
  pickedMem = { urls: safe, at: Date.now() };
  try {
    if (chrome.storage.session) await chrome.storage.session.set({ picked: pickedMem });
  } catch {}
}
async function wasPicked(...urls) {
  let p = pickedMem;
  try {
    if (chrome.storage.session) {
      const stored = (await chrome.storage.session.get({ picked: null })).picked;
      if (stored && typeof stored.at === "number" && stored.at > p.at) p = stored;
    }
  } catch {}
  if (!Array.isArray(p.urls) || !p.urls.length || Date.now() - p.at > PICKED_MS) return false;
  const hit = urls.some((u) => u && p.urls.includes(u.split("#")[0]));
  // one right-click, one download
  if (hit) rememberPicked([]);
  return hit;
}

async function wasPosted(...urls) {
  await loadPosted();
  const now = Date.now();
  let pruned = false;
  const hit = urls.some((u) => {
    if (!u) return false;
    const key = u.split("#")[0].split("?")[0];
    const at = posted.get(key);
    if (!at) return false;
    if (now - at < POSTED_MS) return true;
    posted.delete(key);
    pruned = true;
    return false;
  });
  if (pruned) schedulePersistPosted();
  return hit;
}

function extOf(nameOrUrl) {
  if (!nameOrUrl) return "";
  let base = String(nameOrUrl);
  try {
    if (/^https?:/i.test(base)) base = new URL(base).pathname;
  } catch {}
  base = base.split(/[\\/]/).pop() || "";
  const dot = base.lastIndexOf(".");
  return dot > 0 && dot + 1 < base.length ? base.slice(dot + 1).toLowerCase() : "";
}

function skippedExt(item, list) {
  if (!Array.isArray(list) || !list.length) return false;
  const ext = extOf(item.filename) || extOf(item.finalUrl) || extOf(item.url);
  if (!ext) return false;
  return list.some((raw) => String(raw).trim().toLowerCase().replace(/^\./, "") === ext);
}

async function settings() {
  await settingsReady;
  if (cachedSettings) return Object.assign({}, DEFAULTS, cachedSettings);
  const loaded = Object.assign({}, DEFAULTS, await chrome.storage.sync.get(DEFAULTS));
  cachedSettings = loaded;
  cachedEnabled = !!loaded.enabled;
  return Object.assign({}, loaded);
}

function hostOf(url) {
  try {
    return new URL(url).hostname.toLowerCase().replace(/\.+$/, "");
  } catch {
    return "";
  }
}

function normalizeExcluded(entry) {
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

function excludedHost(host, list) {
  const h = String(host || "").toLowerCase().replace(/\.+$/, "");
  if (!h) return false;
  return list.some((s) => {
    const d = normalizeExcluded(s);
    return d && (h === d || h.endsWith("." + d));
  });
}

async function wasAltClicked(...urls) {
  let state = altState;
  try {
    if (chrome.storage.session) {
      const stored = (await chrome.storage.session.get({ altState: null })).altState;
      if (stored && typeof stored.until === "number" && stored.until > state.until) state = stored;
    }
  } catch {}
  if (Date.now() >= state.until) return false;
  if (!state.url || urls.some((u) => u && u.split("#")[0] === state.url)) {
    altState = { until: 0, url: "" };
    try {
      if (chrome.storage.session) await chrome.storage.session.set({ altState });
    } catch {}
    return true;
  }
  return false;
}

// The site's cookies for the address, from the store of the window the download belongs to (a private window's own). Chrome names
// the stores "0" (the normal windows) and "1", "2"... (private ones); Firefox "firefox-default", "firefox-private" and
// "firefox-container-N". A menu click in Firefox knows its tab's store, which covers containers too.
const DEFAULT_STORES = ["0", "firefox-default"];
function isPrivateStore(id) {
  return id === "firefox-private" || !(DEFAULT_STORES.includes(id) || String(id).startsWith("firefox-container"));
}

async function cookieHeader(url, incognito, storeId) {
  try {
    let id = storeId;
    if (!id) {
      const stores = await chrome.cookies.getAllCookieStores();
      const wanted = (s) => (incognito ? isPrivateStore(s.id) : DEFAULT_STORES.includes(s.id));
      const store = stores.find((s) => s.tabIds.length && wanted(s)) || stores.find(wanted);
      id = store && store.id;
    }
    // Never fall back to the default (non-private) cookie store for an incognito download.
    if (incognito && !id) return "";
    const all = await chrome.cookies.getAll(id ? { url, storeId: id } : { url });
    return all.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

function send(msg) {
  return new Promise((resolve) => {
    try {
      const extensionVersion = chrome.runtime.getManifest?.().version;
      const body = extensionVersion ? { ...msg, extensionVersion } : msg;
      chrome.runtime.sendNativeMessage(HOST, body, (reply) => {
        if (chrome.runtime.lastError) resolve({ ok: false, error: chrome.runtime.lastError.message });
        else resolve(reply || { ok: false, error: "no answer" });
      });
    } catch (e) {
      resolve({ ok: false, error: String(e) });
    }
  });
}

// Persistent native messaging port reused by popup status/control calls so polling every 1.5 s
// does not spawn a new hyperdownload.exe process per tick. Closes automatically after 10 s idle.
let nativePort = null;
let nativeIdleTimer = null;
let nativeReqSeq = 0;
const nativeWaiters = new Map();

function closeNativePort() {
  if (nativeIdleTimer) {
    clearTimeout(nativeIdleTimer);
    nativeIdleTimer = null;
  }
  const p = nativePort;
  nativePort = null;
  if (p) {
    try {
      p.disconnect();
    } catch {}
  }
  for (const [, done] of nativeWaiters) done({ ok: false, error: "disconnected" });
  nativeWaiters.clear();
}

function bumpNativeIdle() {
  if (nativeIdleTimer) clearTimeout(nativeIdleTimer);
  nativeIdleTimer = setTimeout(closeNativePort, 10000);
}

function ensureNativePort() {
  if (nativePort) return nativePort;
  if (typeof chrome.runtime.connectNative !== "function") return null;
  try {
    const p = chrome.runtime.connectNative(HOST);
    p.onMessage.addListener((reply) => {
      if (reply && reply._reqId != null) {
        if (nativeWaiters.has(reply._reqId)) {
          const done = nativeWaiters.get(reply._reqId);
          nativeWaiters.delete(reply._reqId);
          const clean = Object.assign({}, reply);
          delete clean._reqId;
          done(clean);
        }
        // Unknown _reqId (e.g. a late reply after timeout): discard instead of misrouting to another waiter.
      } else if (nativeWaiters.size > 0) {
        const firstKey = nativeWaiters.keys().next().value;
        const done = nativeWaiters.get(firstKey);
        nativeWaiters.delete(firstKey);
        done(reply || { ok: false, error: "no answer" });
      }
      bumpNativeIdle();
    });
    p.onDisconnect.addListener(() => {
      const err = (chrome.runtime.lastError && chrome.runtime.lastError.message) || "disconnected";
      if (nativePort === p) nativePort = null;
      if (nativeIdleTimer) {
        clearTimeout(nativeIdleTimer);
        nativeIdleTimer = null;
      }
      for (const [, done] of nativeWaiters) done({ ok: false, error: err });
      nativeWaiters.clear();
    });
    nativePort = p;
    bumpNativeIdle();
    return p;
  } catch {
    return null;
  }
}

function sendViaPort(msg) {
  const p = ensureNativePort();
  if (!p) return send(msg);
  return new Promise((resolve) => {
    const reqId = ++nativeReqSeq;
    const timer = setTimeout(() => {
      if (nativeWaiters.has(reqId)) {
        nativeWaiters.delete(reqId);
        closeNativePort();
        resolve({ ok: false, error: "timeout" });
      }
    }, 8000);
    nativeWaiters.set(reqId, (res) => {
      clearTimeout(timer);
      resolve(res);
    });
    bumpNativeIdle();
    try {
      p.postMessage(Object.assign({}, msg, { _reqId: reqId }));
    } catch (e) {
      clearTimeout(timer);
      nativeWaiters.delete(reqId);
      closeNativePort();
      resolve({ ok: false, error: String(e) });
    }
  });
}

function eligible(item, s) {
  const url = item.finalUrl || item.url;
  return s.enabled && /^https?:/i.test(url) && item.byExtensionId !== chrome.runtime.id;
}

// Wraps chrome.downloads.* calls in callback mode when supported so Chromium reads chrome.runtime.lastError
// and never logs "Unchecked runtime.lastError: Invalid downloadId" when a download disappears mid-flight.
function dlCall(method, arg) {
  return new Promise((resolve) => {
    try {
      const fn = chrome.downloads && chrome.downloads[method];
      if (typeof fn !== "function") return resolve();
      const ret = fn.call(chrome.downloads, arg, () => {
        void chrome.runtime.lastError;
        resolve();
      });
      if (ret && typeof ret.then === "function") ret.then(() => resolve(), () => resolve());
    } catch {
      resolve();
    }
  });
}

// Firefox has no onDeterminingFilename: the download is decided right after it is created, with it held meanwhile.
const HAS_DETERMINING = !!chrome.downloads.onDeterminingFilename;

// held the moment it exists
chrome.downloads.onCreated.addListener(async (item) => {
  const url = item.finalUrl || item.url;
  if (settled.has(item.id)) return;
  if (!/^https?:/i.test(url) || item.byExtensionId === chrome.runtime.id) return;
  // Wait for initial enabled state after SW wake so we never pause/resume when the user disabled the extension.
  if (cachedEnabled === null) {
    await settingsReady;
    if (settled.has(item.id)) return;
  }
  if (cachedEnabled === false) return;
  await dlCall("pause", item.id);
  const s = await settings();
  cachedEnabled = !!s.enabled;
  if (settled.get(item.id) === "taken") return;
  // decided for the browser while the hold was on its way (or extension was switched off): undo the hold immediately
  if (!eligible(item, s) || settled.get(item.id) === "browser") {
    await dlCall("resume", item.id);
    if (!eligible(item, s)) return;
  }
  if (HAS_DETERMINING) return;
  try {
    const [now] = await chrome.downloads.search({ id: item.id });
    // a small file can be finished (or already stopped) before it was held: it stays with the browser
    if (now && (now.state === "complete" || now.state === "interrupted")) return;
    await decide(Object.assign({}, item, now));
  } catch (e) {
    console.debug(`HyperDownload: ${e}`);
    settle(item.id, "browser");
    await dlCall("resume", item.id);
  }
});

async function decide(item) {
  const giveBack = async (why) => {
    console.debug(`HyperDownload: left to the browser (${why}): ${item.url}`);
    settle(item.id, "browser");
    // (a download that was never ours to take, as with the extension switched off, is not worth a line)
    if (why !== "not taken") note(item, `left to the browser: ${why}`);
    await dlCall("resume", item.id);
  };
  const s = await settings();
  const url = item.url;
  const finalUrl = item.finalUrl || item.url;
  if (!eligible(item, s)) return giveBack("not taken");
  if (s.skipPrivate && item.incognito) return giveBack("private window");
  if (await wasAltClicked(url, finalUrl)) return giveBack("Alt was held");
  if (await wasPicked(url, finalUrl)) return giveBack("Save as picked");
  if (excludedHost(hostOf(url), s.excluded) || excludedHost(hostOf(finalUrl), s.excluded)) return giveBack("site left to the browser");
  if (skippedExt(item, s.skipExts)) return giveBack("file type skipped");
  if (await wasPosted(url, finalUrl)) return giveBack("it answered a form");
  const size = item.totalBytes > 0 ? item.totalBytes : item.fileSize;
  if (size > 0 && size < s.minMb * 1024 * 1024) return giveBack("small file");

  const held = reserve(url, finalUrl);
  if (!held) {
    settle(item.id, "taken");
    note(item, "already downloading (same link tapped again)", true);
    badge(-1, "OK", "#1a7f37");
    await dlCall("cancel", item.id);
    await dlCall("erase", { id: item.id });
    return;
  }

  const name = (item.filename || "").split(/[\\/]/).pop();
  const reply = await send({
    type: "add",
    url,
    finalUrl: finalUrl !== url ? finalUrl : undefined,
    name: name || undefined,
    referer: safeReferer(url, item.referrer || ""),
    cookie: (await cookieHeader(url, item.incognito)) || undefined,
    userAgent: navigator.userAgent,
    size: size > 0 ? size : undefined,
    incognito: !!item.incognito,
  });
  // (issue 9: "no feedback of any kind that the download actually started": the toolbar button's badge says it, as it does for
  // the right-click entry; a failure of HyperDownload's own shows too, the download then going on in the browser.
  // The refusal toast itself is already posted by host.rs::add().)
  if (!reply.ok) {
    release(held);
    badge(-1, "!", "#c42b1c");
    return giveBack(`HyperDownload: ${reply.error}`);
  }
  settle(item.id, "taken");
  note(item, reply.resumed ? "auto-resumed by HyperDownload" : "taken by HyperDownload", true);
  badge(-1, "OK", "#1a7f37");
  // HyperDownload has it: the browser's own copy goes
  await dlCall("cancel", item.id);
  await dlCall("erase", { id: item.id });
}

// the decision, before the browser settles the file's place ("Save as" waits for it: returning true holds it)
if (HAS_DETERMINING)
  chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
    decide(item)
      .catch(async (e) => {
        console.debug(`HyperDownload: ${e}`);
        settle(item.id, "browser");
        await dlCall("resume", item.id);
      })
      .finally(() => {
        if (settled.get(item.id) === "taken") return;
        try {
          suggest();
        } catch {}
      });
    return true;
  });

// ---- the right-click menu: "Download with HyperDownload" on links, images, video and audio

const MENU_ID = "hyperdownload-download";
let menuChain = Promise.resolve();

function syncMenu() {
  menuChain = menuChain
    .then(() => settings())
    .then(
      (s) =>
        new Promise((resolve) => {
          try {
            chrome.contextMenus.removeAll(() => {
              void chrome.runtime.lastError;
              if (!s.contextMenu) return resolve();
              chrome.contextMenus.create(
                { id: MENU_ID, title: "Download with HyperDownload", contexts: ["link", "image", "video", "audio"] },
                () => {
                  void chrome.runtime.lastError;
                  resolve();
                }
              );
            });
          } catch (e) {
            console.debug(`HyperDownload: no menu: ${e}`);
            resolve();
          }
        })
    )
    .catch(() => {});
  return menuChain;
}
chrome.runtime.onInstalled.addListener(syncMenu);
chrome.runtime.onStartup.addListener(() => {
  syncMenu();
  try {
    if (chrome.action && chrome.action.setBadgeText) chrome.action.setBadgeText({ text: "" });
  } catch {}
});
if (chrome.storage.onChanged) {
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === "sync") {
      if (!cachedSettings) cachedSettings = Object.assign({}, DEFAULTS);
      for (const [k, c] of Object.entries(changes)) {
        if (k in DEFAULTS) {
          cachedSettings[k] = c.newValue === undefined ? DEFAULTS[k] : c.newValue;
          changedDuringLoad.add(k);
        }
      }
      if (changes.contextMenu) syncMenu();
      if (changes.enabled) cachedEnabled = !!changes.enabled.newValue;
    }
  });
}

// What the menu was opened on: a link wins (a picture that is a link goes by its link, as "Save link as" does); otherwise the
// picture, video or audio file itself.
function menuTarget(info) {
  const url = info.linkUrl || info.srcUrl || "";
  return /^(https?:|magnet:)/i.test(url) ? url : "";
}

// The little badge on the toolbar button says how it went (no notification permission is needed for that).
const badgeTimers = new Map();
function badge(tabId, text, color) {
  try {
    const clearErr = () => void chrome.runtime.lastError;
    const scope = tabId >= 0 ? { tabId } : {};
    chrome.action.setBadgeBackgroundColor({ color, ...scope }, clearErr);
    chrome.action.setBadgeText({ text, ...scope }, clearErr);
    const key = tabId >= 0 ? tabId : -1;
    const old = badgeTimers.get(key);
    if (old) clearTimeout(old);
    badgeTimers.set(
      key,
      setTimeout(() => {
        badgeTimers.delete(key);
        chrome.action.setBadgeText({ text: "", ...scope }, clearErr);
      }, 3000)
    );
  } catch {}
}

function labelFromUrl(url) {
  if (!url) return "";
  try {
    if (/^magnet:/i.test(url)) {
      const m = /[?&]dn=([^&]+)/i.exec(url);
      return m ? decodeURIComponent(m[1].replace(/\+/g, " ")) : "magnet";
    }
    const u = new URL(url);
    const base = u.pathname.split("/").filter(Boolean).pop() || "";
    return base ? decodeURIComponent(base) : "";
  } catch {
    return "";
  }
}

function safeReferer(url, rawRef) {
  if (!/^https?:/i.test(url) || !/^https?:/i.test(rawRef)) return undefined;
  try {
    const dst = new URL(url);
    const r = new URL(rawRef);
    if (r.protocol === "https:" && dst.protocol === "http:") return undefined;
    if (r.origin === dst.origin) return rawRef;
    return `${r.origin}/`;
  } catch {
    return undefined;
  }
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== MENU_ID) return;
  const tabId = tab && tab.id >= 0 ? tab.id : -1;
  const url = menuTarget(info);
  if (!url) return badge(tabId, "!", "#c42b1c");
  // The user explicitly chose HyperDownload from the menu; clear any "Save as" picked note.
  rememberPicked([]);
  const rawRef = info.frameUrl || info.pageUrl || (tab && tab.url) || "";
  const web = /^https?:/i.test(url);
  const safeRef = safeReferer(url, rawRef);
  let sourcePage;
  if (/^https?:/i.test(rawRef)) {
    try {
      const pu = new URL(rawRef);
      sourcePage = `${pu.origin}${pu.pathname}`;
    } catch {}
  }
  const held = reserve(url);
  if (!held) {
    badge(tabId, "OK", "#1a7f37");
    return;
  }
  const reply = await send({
    type: "add",
    url,
    referer: safeRef,
    sourcePage,
    cookie: web ? (await cookieHeader(url, !!(tab && tab.incognito), tab && tab.cookieStoreId)) || undefined : undefined,
    userAgent: navigator.userAgent,
    incognito: !!(tab && tab.incognito),
  });
  if (!reply.ok) {
    release(held);
    console.debug(`HyperDownload: ${reply.error}`);
  }
  note(
    { url, filename: labelFromUrl(url), incognito: !!(tab && tab.incognito) },
    reply.ok
      ? reply.resumed
        ? "auto-resumed by HyperDownload (from the menu)"
        : "taken by HyperDownload (from the menu)"
      : `not taken from the menu: ${reply.error}`,
    !!reply.ok
  );
  badge(tabId, reply.ok ? "OK" : "!", reply.ok ? "#1a7f37" : "#c42b1c");
});
