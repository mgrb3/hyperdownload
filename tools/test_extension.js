// Runs extension/background.js against a made-up browser and checks what happens to a download:
//     node tools/test_extension.js
//
// A browser's two events for one download (it exists: onCreated; its name is known: onDeterminingFilename) do not come in a fixed
// order relative to the extension's own waits, so each case is run with the hold fast and with the hold slow.

const fs = require("fs");
const path = require("path");
const vm = require("vm");

const source = fs.readFileSync(path.join(__dirname, "..", "extension", "background.js"), "utf8");

function browser({ holdDelay, hostAnswers, stored }) {
  const state = new Map(); // id -> "in_progress" | "paused" | "cancelled"
  const listeners = { created: [], determining: [], message: [], installed: [], storageChanged: [] };
  const local = { log: [] };
  const menuItems = [];
  let gets = 0;
  const later = (ms, value) => new Promise((r) => setTimeout(() => r(value), ms));
  const chrome = {
    runtime: {
      id: "this-extension",
      lastError: undefined,
      onMessage: { addListener: (f) => listeners.message.push(f) },
      onInstalled: { addListener: (f) => listeners.installed.push(f) },
      onStartup: { addListener() {} },
      sendNativeMessage: (_host, msg, done) => setTimeout(() => done(hostAnswers(msg)), 5),
    },
    webRequest: { onBeforeRequest: { addListener() {} } },
    storage: {
      // the first read (the cachedEnabled warmup + hold's) may be slow, as a real one can be
      sync: { get: (d) => later(gets++ === 1 ? holdDelay : 1, Object.assign({}, d, stored)) },
      local: {
        get: (d) => later(1, Object.assign({}, d, JSON.parse(JSON.stringify(local)))),
        set: (v) => later(1, Object.assign(local, JSON.parse(JSON.stringify(v)))),
      },
      onChanged: { addListener: (f) => listeners.storageChanged.push(f) },
    },
    cookies: { getAllCookieStores: async () => [{ id: "0", tabIds: [1] }], getAll: async () => [] },
    downloads: {
      onCreated: { addListener: (f) => listeners.created.push(f) },
      onDeterminingFilename: { addListener: (f) => listeners.determining.push(f) },
      pause: async (id) => {
        if (state.get(id) === "cancelled") throw new Error("gone");
        state.set(id, "paused");
      },
      resume: async (id) => {
        if (state.get(id) === "paused") state.set(id, "in_progress");
      },
      cancel: async (id) => state.set(id, "cancelled"),
      erase: async () => {},
      search: async ({ id }) => [{ id, state: state.get(id) }],
    },
    contextMenus: {
      removeAll(cb) {
        menuItems.length = 0;
        if (cb) cb();
      },
      create(item, cb) {
        menuItems.push(item);
        if (cb) cb();
      },
      onClicked: { addListener: (f) => (listeners.menuClicked = listeners.menuClicked || []).push(f) },
    },
    // (issue 9: what the toolbar badge said, for the check after the cases)
    action: { setBadgeBackgroundColor() {}, setBadgeText({ text }) { if (text) BADGES.add(text); } },
    runtime_getURL: true,
  };
  chrome.runtime.getURL = (p) => `chrome-extension://this-extension/${p || ""}`;
  return { chrome, state, listeners, local, menuItems };
}

const BADGES = new Set();

async function run(name, { holdDelay, item, hostAnswers = () => ({ ok: true }), stored = {}, picked }, expect) {
  const b = browser({ holdDelay, hostAnswers, stored });
  const context = { chrome: b.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, clearTimeout, Date, Map, Promise, Object, String, JSON };
  vm.createContext(context);
  vm.runInContext(source, context);
  b.state.set(item.id, "in_progress");
  // (issue 12: alt.js told the addresses under the pointer when the menu opened)
  if (picked) for (const f of b.listeners.message) f({ picked }, {}, () => {});
  for (const f of b.listeners.created) f(item);
  for (const f of b.listeners.determining) f(item, () => {});
  await new Promise((r) => setTimeout(r, 250));
  const got = { state: b.state.get(item.id), said: (b.local.log[0] || {}).what };
  const ok = got.state === expect.state && (expect.said === undefined || String(got.said).startsWith(expect.said));
  console.log(`${ok ? "ok  " : "FAIL"} ${name}: ${got.state}, "${got.said}"`);
  return ok;
}

(async () => {
  const big = { id: 1, url: "https://example.com/big.zip", finalUrl: "https://example.com/big.zip", filename: "big.zip", totalBytes: 50 << 20 };
  const small = { id: 2, url: "https://example.com/small.txt", finalUrl: "https://example.com/small.txt", filename: "small.txt", totalBytes: 2000 };
  const results = [];
  for (const holdDelay of [1, 80]) {
    const speed = holdDelay === 1 ? "hold first" : "hold lands late";
    results.push(await run(`a big file is taken (${speed})`, { holdDelay, item: big }, { state: "cancelled", said: "taken by HyperDownload" }));
    // the case of issue 1: left to the browser, the download has to RUN there, whenever the hold lands
    results.push(await run(`a small file runs on in the browser (${speed})`, { holdDelay, item: small }, { state: "in_progress", said: "left to the browser: small file" }));
    results.push(
      await run(
        `a file HyperDownload refuses runs on in the browser (${speed})`,
        {
          holdDelay,
          item: big,
          hostAnswers: (msg) => {
            if (msg && msg.type === "notify") throw new Error("unexpected duplicate notify");
            return { ok: false, error: "not running" };
          },
        },
        { state: "in_progress", said: "left to the browser: HyperDownload: not running" }
      )
    );
    results.push(await run(`an excluded site's file runs on in the browser (${speed})`, { holdDelay, item: big, stored: { excluded: ["example.com"] } }, { state: "in_progress", said: "left to the browser: site left" }));
  }
  // issue 12: "Save image as..." on a big (or unsized) file keeps the browser's own Save window
  results.push(await run("a right-clicked address runs on in the browser", { holdDelay: 1, item: big, picked: [big.url] }, { state: "in_progress", said: "left to the browser: Save as" }));
  results.push(await run("another address is still taken after a right-click", { holdDelay: 1, item: big, picked: ["https://example.com/other.zip"] }, { state: "cancelled", said: "taken by HyperDownload" }));
  results.push(await run("private window download skipped when skipPrivate is on", { holdDelay: 1, item: Object.assign({}, big, { incognito: true }), stored: { skipPrivate: true } }, { state: "in_progress", said: "undefined" }));
  results.push(await run("private window download skipped by default (skipPrivate unset)", { holdDelay: 1, item: Object.assign({}, big, { incognito: true }), stored: {} }, { state: "in_progress", said: "undefined" }));
  // Cross-origin Referer trimmed to origin before sending to native host
  {
    let seenReferer = null;
    const okRef = await run(
      "cross-origin referer trimmed to origin",
      {
        holdDelay: 1,
        item: Object.assign({}, big, { referrer: "https://forum.example.org/thread/123?secret=tok" }),
        hostAnswers: (msg) => {
          seenReferer = msg.referer;
          return { ok: true };
        },
      },
      { state: "cancelled", said: "taken by HyperDownload" }
    );
    const okExact = seenReferer === "https://forum.example.org/";
    console.log(`${okExact ? "ok  " : "FAIL"} referer sent to host is origin-only: "${seenReferer}"`);
    results.push(okRef && okExact);
  }
  // Incognito POST requests must not be captured in posted map
  {
    const b = browser({ holdDelay: 1, hostAnswers: () => ({ ok: true }), stored: {} });
    let capturedBeforeReq = null;
    b.chrome.webRequest.onBeforeRequest.addListener = (fn) => (capturedBeforeReq = fn);
    const sessionData = {};
    b.chrome.storage.session = {
      get: async (d) => Object.assign({}, d, sessionData),
      set: async (v) => Object.assign(sessionData, v),
    };
    const ctx = { chrome: b.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, clearTimeout, Date, Map, Promise, Object, String, JSON };
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    if (capturedBeforeReq) {
      capturedBeforeReq({ method: "POST", url: "https://example.com/submit?k=1", tabId: 5, incognito: false, requestBody: { formData: { a: ["1"] } } });
      capturedBeforeReq({ method: "POST", url: "https://example.com/secret?k=2", tabId: 6, incognito: true, requestBody: { formData: { s: ["2"] } } });
      await new Promise((r) => setTimeout(r, 180));
    }
    const keys = Object.keys(sessionData.posted || {});
    const okPost = keys.length === 1 && keys[0] === "https://example.com/submit";
    console.log(`${okPost ? "ok  " : "FAIL"} incognito POST not captured in posted map: keys=${JSON.stringify(keys)}`);
    results.push(okPost);
  }
  results.push(await run("skipped file extension stays in the browser", { holdDelay: 1, item: Object.assign({}, big, { filename: "guide.pdf", finalUrl: "https://example.com/guide.pdf" }), stored: { skipExts: ["pdf", ".svg"] } }, { state: "in_progress", said: "left to the browser: file type skipped" }));
  results.push(await run("switched off, nothing is held or noted", { holdDelay: 1, item: big, stored: { enabled: false } }, { state: "in_progress", said: "undefined" }));
  // right-click context menu toggle
  {
    const bOn = browser({ holdDelay: 1, hostAnswers: () => ({ ok: true }), stored: { contextMenu: true } });
    const ctxOn = { chrome: bOn.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, Date, Map, Promise, Object, String, JSON };
    vm.createContext(ctxOn);
    vm.runInContext(source, ctxOn);
    for (const f of bOn.listeners.installed) f();
    await new Promise((r) => setTimeout(r, 30));
    const okOn = bOn.menuItems.length === 1;
    const bOff = browser({ holdDelay: 1, hostAnswers: () => ({ ok: true }), stored: { contextMenu: false } });
    const ctxOff = { chrome: bOff.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, Date, Map, Promise, Object, String, JSON };
    vm.createContext(ctxOff);
    vm.runInContext(source, ctxOff);
    for (const f of bOff.listeners.installed) f();
    await new Promise((r) => setTimeout(r, 30));
    const okOff = bOff.menuItems.length === 0;
    const okMenu = okOn && okOff;
    console.log(`${okMenu ? "ok  " : "FAIL"} context menu toggle adds/removes menu item: on=${bOn.menuItems.length}, off=${bOff.menuItems.length}`);
    results.push(okMenu);
  }
  // options_ui sender (with sender.tab set) is allowed to query status, external page is rejected
  {
    const b = browser({ holdDelay: 1, hostAnswers: (m) => ({ ok: true, type: m.type, running: true }), stored: {} });
    const ctx = { chrome: b.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, clearTimeout, Date, Map, Promise, Object, String, JSON };
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    let extReply = null;
    let tabReply = null;
    for (const f of b.listeners.message) {
      f({ status: true }, { id: "this-extension", url: "chrome-extension://this-extension/options.html", tab: { id: 9 } }, (r) => (extReply = r));
      f({ status: true }, { id: "other-ext", url: "https://evil.example/", tab: { id: 10 } }, (r) => (tabReply = r));
    }
    await new Promise((r) => setTimeout(r, 40));
    const okSender = !!(extReply && extReply.ok && extReply.type === "status") && tabReply === null;
    console.log(`${okSender ? "ok  " : "FAIL"} options_ui sender allowed with sender.tab, external denied`);
    results.push(okSender);
  }
  // contextMenus click logs real filename (not just hostname) and magnet dn=
  {
    const b = browser({ holdDelay: 1, hostAnswers: () => ({ ok: true }), stored: { contextMenu: true } });
    const ctx = { chrome: b.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, clearTimeout, Date, Map, Promise, Object, String, JSON };
    vm.createContext(ctx);
    vm.runInContext(source, ctx);
    for (const f of b.listeners.menuClicked || []) {
      f({ menuItemId: "hyperdownload-download", linkUrl: "https://example.com/files/archive%20one.zip" }, { id: 1, url: "https://example.com/" });
    }
    await new Promise((r) => setTimeout(r, 40));
    const name1 = (b.local.log[0] || {}).name;
    for (const f of b.listeners.menuClicked || []) {
      f({ menuItemId: "hyperdownload-download", linkUrl: "magnet:?xt=urn:btih:0123456789&dn=My+Release.mkv" }, { id: 1, url: "https://example.com/" });
    }
    await new Promise((r) => setTimeout(r, 40));
    const name2 = (b.local.log[0] || {}).name;
    const okName = name1 === "archive one.zip" && name2 === "My Release.mkv";
    console.log(`${okName ? "ok  " : "FAIL"} contextMenus logs decoded filename and magnet dn=: "${name1}", "${name2}"`);
    results.push(okName);
  }
  // magnetClick from content script: enabled passes sourcePage, disabled/excluded/non-magnet fall back
  {
    const runMagnet = async (msg, sender, stored = {}) => {
      let hostMsg = null;
      const b = browser({
        holdDelay: 1,
        hostAnswers: (m) => {
          hostMsg = m;
          return { ok: true };
        },
        stored,
      });
      const ctx = { chrome: b.chrome, console: { debug() {} }, navigator: { userAgent: "test" }, URL, setTimeout, clearTimeout, Date, Map, Promise, Object, String, JSON };
      vm.createContext(ctx);
      vm.runInContext(source, ctx);
      let reply = null;
      for (const f of b.listeners.message) {
        f(msg, sender, (r) => (reply = r));
      }
      await new Promise((r) => setTimeout(r, 40));
      return { reply, hostMsg };
    };
    const magnetUrl = "magnet:?xt=urn:btih:0123456789&dn=Anime+Ep1";
    const tabSender = { id: "this-extension", tab: { id: 7, url: "https://nyaa.si/view/12345?foo=bar", incognito: false } };
    const r1 = await runMagnet({ magnetClick: true, url: magnetUrl, pageUrl: tabSender.tab.url }, tabSender, { enabled: true });
    const ok1 = r1.reply && r1.reply.ok === true && r1.hostMsg && r1.hostMsg.sourcePage === "https://nyaa.si/view/12345" && r1.hostMsg.url === magnetUrl;
    const r2 = await runMagnet({ magnetClick: true, url: magnetUrl, pageUrl: tabSender.tab.url }, tabSender, { enabled: false });
    const ok2 = r2.reply && r2.reply.fallback === true && r2.hostMsg === null;
    const r3 = await runMagnet({ magnetClick: true, url: magnetUrl, pageUrl: tabSender.tab.url }, tabSender, { enabled: true, excluded: ["nyaa.si"] });
    const ok3 = r3.reply && r3.reply.fallback === true && r3.hostMsg === null;
    const r4 = await runMagnet({ magnetClick: true, url: "https://example.com/file.zip", pageUrl: tabSender.tab.url }, tabSender, { enabled: true });
    const ok4 = r4.reply && r4.reply.fallback === true && r4.hostMsg === null;
    const r5 = await runMagnet({ magnetClick: true, url: magnetUrl, pageUrl: tabSender.tab.url }, { id: "this-extension", tab: { id: 8, url: "https://nyaa.si/view/1", incognito: true } }, { enabled: true, skipPrivate: true });
    const ok5 = r5.reply && r5.reply.fallback === true && r5.hostMsg === null;
    const okAll = ok1 && ok2 && ok3 && ok4 && ok5;
    console.log(`${okAll ? "ok  " : "FAIL"} magnetClick passes sourcePage and respects disabled/excluded/private/non-magnet: ok1=${ok1} ok2=${ok2} ok3=${ok3} ok4=${ok4} ok5=${ok5}`);
    results.push(okAll);
  }
  let failed = results.filter((r) => !r).length;
  // issue 9: a taken file says OK on the badge, one HyperDownload refused says !
  const badged = BADGES.has("OK") && BADGES.has("!");
  console.log(`${badged ? "ok  " : "FAIL"} the badge says OK for a taken file and ! for a refused one: ${[...BADGES].join(" ")}`);
  if (!badged) failed++;
  console.log(failed ? `${failed} of ${results.length} failed` : `all ${results.length} passed`);
  process.exit(failed ? 1 : 0);
})();
