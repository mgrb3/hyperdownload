// Find the nearest matching element even across Shadow DOM boundaries.
function closestComposed(event, selector) {
  const path = typeof event.composedPath === "function" ? event.composedPath() : [];
  for (const node of path) {
    if (node instanceof Element && node.matches(selector)) return node;
  }
  const t = event.target instanceof Element ? event.target : null;
  return t ? t.closest(selector) : null;
}

function safeSend(msg) {
  try {
    if (!chrome.runtime || !chrome.runtime.id) return;
    const p = chrome.runtime.sendMessage(msg);
    if (p && typeof p.catch === "function") p.catch(() => {});
  } catch {}
}

// A link clicked with Alt held stays with the browser: the background script is told just before the download starts.
document.addEventListener(
  "mousedown",
  (e) => {
    if (!e.isTrusted) return;
    if (e.altKey) {
      const link = closestComposed(e, "a[href]");
      const url = link && /^https?:/i.test(link.href) ? link.href.split("#")[0] : undefined;
      safeSend({ alt: true, url });
    }
    // a left click after a right-click: the menu was left without a choice, the note of what was under it goes
    if (e.button === 0 && told) {
      told = false;
      safeSend({ unpicked: true });
    }
  },
  true
);

// Issue 12: the addresses under the pointer when the browser's menu opens. A download of one of them that follows is the person's
// own "Save image as..." or "Save link as...", which the browser asks "Save as" for; the background script leaves it to the browser.
let told = false;
document.addEventListener(
  "contextmenu",
  (e) => {
    if (!e.isTrusted) return;
    const urls = [];
    const media = closestComposed(e, "img, video, audio, source");
    if (media) urls.push(media.currentSrc || media.src);
    const link = closestComposed(e, "a[href]");
    if (link) urls.push(link.href);
    const list = urls.filter((u) => /^https?:/i.test(u || "")).map((u) => u.split("#")[0]);
    const wasTold = told;
    told = list.length > 0;
    if (list.length > 0 || wasTold) safeSend({ picked: list });
  },
  true
);

// Support Alt+Enter on focused links, and clear right-click note on Escape or window blur.
document.addEventListener(
  "keydown",
  (e) => {
    if (!e.isTrusted) return;
    if (e.key === "Escape" && told) {
      told = false;
      safeSend({ unpicked: true });
    } else if (e.key === "Enter" && e.altKey) {
      const link = closestComposed(e, "a[href]");
      const url = link && /^https?:/i.test(link.href) ? link.href.split("#")[0] : undefined;
      safeSend({ alt: true, url });
    }
  },
  true
);
window.addEventListener("blur", () => {
  if (told) {
    told = false;
    safeSend({ unpicked: true });
  }
});

// Intercept plain left-clicks on magnet: links so the extension can pass the originating page URL
// (sourcePage) to HyperDownload for URL/site category matching. Falls back to normal OS protocol
// handling if the extension is disabled, the site is excluded, or the native host refuses.
let magnetBypass = false;
document.addEventListener(
  "click",
  (e) => {
    if (magnetBypass || !e.isTrusted || e.button !== 0 || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
    const link = closestComposed(e, "a[href]");
    if (!link) return;
    const href = link.getAttribute("href") || link.href || "";
    if (!/^magnet:\?/i.test(href)) return;
    if (!chrome.runtime || !chrome.runtime.id) return;
    e.preventDefault();
    e.stopPropagation();
    const fallbackOpen = () => {
      magnetBypass = true;
      try {
        const a = document.createElement("a");
        a.href = link.href;
        a.style.display = "none";
        (document.body || document.documentElement).appendChild(a);
        a.click();
        a.remove();
      } catch {
        location.href = link.href;
      } finally {
        setTimeout(() => {
          magnetBypass = false;
        }, 50);
      }
    };
    try {
      chrome.runtime.sendMessage(
        { magnetClick: true, url: link.href, pageUrl: location.href },
        (reply) => {
          if (chrome.runtime.lastError || !reply || reply.fallback) fallbackOpen();
        }
      );
    } catch {
      fallbackOpen();
    }
  },
  true
);
