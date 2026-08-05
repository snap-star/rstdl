// rstdl browser extension — background service worker (Manifest V3).
//
// Intercepts browser downloads and hands them to a running rstdl instance
// via its local HTTP API (http://127.0.0.1:4578). If rstdl is not running,
// the download falls through to the normal browser download.

const DEFAULT_PORT = "4578";

const DEFAULTS = {
  enabled: true,
  // "extensions" -> only intercept files matching the list below
  // "all"        -> intercept every download
  mode: "extensions",
  extensions:
    "mp4,mkv,avi,mov,wmv,flv,webm,mp3,flac,wav,m4a,zip,rar,7z,tar,gz,tgz,bz2,xz,iso,img,exe,msi,deb,rpm,apk,pdf,epub,cbr,cbz,torrent,bin,dmg,pkg",
  // surface download events (Completed / Failed / Corrupt) as browser
  // notifications while rstdl is running
  browserNotify: true,
  port: DEFAULT_PORT,
};

function getHost(port) {
  return "http://127.0.0.1:" + (port || DEFAULT_PORT);
}

// Cached port — updated from chrome.storage on init and whenever settings change.
let cachedPort = DEFAULT_PORT;
chrome.storage.sync.get({ port: DEFAULT_PORT }, (r) => {
  cachedPort = r.port || DEFAULT_PORT;
});

// Pick up a port change made elsewhere (e.g. a second popup) without waiting
// for the service worker to restart.
chrome.storage.onChanged.addListener((changes, area) => {
  if (area === "sync" && changes.port) {
    cachedPort = changes.port.newValue || DEFAULT_PORT;
  }
});

// ------------------------------------------------------------------ events

// High-water mark of the last /events?since= we consumed. Persisted in
// chrome.storage.local so a restarted service worker doesn't replay history.
let lastSeq = null;
chrome.storage.local.get({ lastSeq: null }, (r) => {
  lastSeq = r.lastSeq;
});

async function pollEvents() {
  try {
    const since = lastSeq == null ? 0 : lastSeq;
    const resp = await fetch(getHost(cachedPort) + "/events?since=" + since, {
      method: "GET",
    });
    if (!resp.ok) return;
    const j = await resp.json();
    const evs = Array.isArray(j.events) ? j.events : [];
    // First contact after a fresh install/restart: adopt the watermark
    // without replaying events that happened before we were watching.
    if (lastSeq == null) {
      if (typeof j.seq === "number") lastSeq = j.seq;
    } else {
      for (const ev of evs) {
        chrome.storage.sync.get(DEFAULTS, (s) => {
          if (s.browserNotify) showEvent(ev);
        });
      }
      if (typeof j.seq === "number") lastSeq = j.seq;
    }
    chrome.storage.local.set({ lastSeq });
  } catch (_) {
    // rstdl not running — retry on the next tick.
  }
}

// Monotonic id counter so notifications never collide — server `seq` values
// reset on an rstdl restart, which would otherwise silently replace an older
// notification that shared the same id.
let notifSeq = 0;
function showEvent(ev) {
  notifSeq += 1;
  const kind = (ev.kind || "Event").toString();
  const title = (ev.title || "").toString();
  const body = (ev.body || "").toString();
  chrome.notifications.create("rstdl-" + Date.now() + "-" + notifSeq, {
    type: "basic",
    iconUrl: "icons/icon48.png",
    title: "rstdl · " + kind,
    message: body ? title + " — " + body : title,
    priority: 2,
  });
}

// Use chrome.alarms for periodic polling — the supported mechanism in MV3
// service workers. `setInterval` dies when the worker is suspended. Note that
// Chrome clamps the period to its ~30 s minimum, so event latency is bounded
// by that rather than the value below.
function startEventPolling() {
  pollEvents();
  chrome.alarms.create("rstdl-poll", { periodInMinutes: 0.5 });
}

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === "rstdl-poll") {
    pollEvents();
  }
});

chrome.runtime.onInstalled.addListener(() => {
  chrome.storage.sync.get(DEFAULTS, (s) => chrome.storage.sync.set(s));
  createMenus();
  startEventPolling();
});
chrome.runtime.onStartup.addListener(() => {
  createMenus();
  startEventPolling();
});

// ------------------------------------------------------------------ setup

function createMenus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "rstdl-link",
      title: "Download with rstdl",
      contexts: ["link"],
    });
    chrome.contextMenus.create({
      id: "rstdl-selection",
      title: "Download selected URL with rstdl",
      contexts: ["selection"],
    });
    chrome.contextMenus.create({
      id: "rstdl-page",
      title: "Send this page URL to rstdl",
      contexts: ["page"],
    });
  });
}

chrome.contextMenus.onClicked.addListener((info) => {
  let url = info.linkUrl;
  if (!url && info.menuItemId === "rstdl-selection" && info.selectionText) {
    const t = info.selectionText.trim();
    if (/^https?:\/\//i.test(t)) url = t;
  }
  if (!url && info.menuItemId === "rstdl-page") url = info.pageUrl;
  if (!url) return;
  chrome.storage.sync.get(DEFAULTS, (s) => {
    if (s.enabled) send(url, info.pageUrl, null);
  });
});

// -------------------------------------------------------- download capture

chrome.downloads.onCreated.addListener((item) => {
  chrome.storage.sync.get(DEFAULTS, (s) => {
    if (!s.enabled) return;
    const url = item.url;
    if (
      !url ||
      url.startsWith("blob:") ||
      url.startsWith("data:") ||
      url.startsWith("chrome-extension:")
    ) {
      return;
    }
    if (isTorrent(url)) {
      // Magnets and .torrent links always go to the torrent engine.
      send(url, item.referrer, null).then((ok) => {
        if (ok) cancel(item.id);
      });
      return;
    }
    if (!shouldIntercept(url, s)) return;
    send(url, item.referrer, item.filename).then((ok) => {
      if (ok) cancel(item.id);
    });
  });
});

async function cancel(id) {
  try {
    await chrome.downloads.cancel(id);
  } catch (_) {}
  try {
    await chrome.downloads.erase({ id });
  } catch (_) {}
}

function isTorrent(url) {
  return url.startsWith("magnet:") || /\.torrent($|\?)/i.test(url);
}

function shouldIntercept(url, s) {
  if (s.mode === "all") return true;
  if (s.mode === "extensions") {
    try {
      const path = new URL(url).pathname.toLowerCase();
      const dot = path.lastIndexOf(".");
      if (dot === -1) return false;
      const ext = path.slice(dot + 1);
      return s.extensions
        .split(",")
        .map((x) => x.trim().toLowerCase())
        .includes(ext);
    } catch (_) {
      return false;
    }
  }
  return false;
}

// ------------------------------------------------------------------ send

async function send(url, referer, filename) {
  try {
    const torrent = isTorrent(url);
    const endpoint = torrent ? "/torrent" : "/download";
    const payload = torrent
      ? { url }
      : { url, filename: filename || null, referer: referer || null };
    const resp = await fetch(getHost(cachedPort) + endpoint, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    if (!resp.ok) return false;
    const j = await resp.json().catch(() => ({}));
    return j.ok === true;
  } catch (_) {
    return false; // rstdl not running -> let the browser download normally
  }
}

// ------------------------------------------------------------- messaging

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg && msg.type === "status") {
    fetch(getHost(cachedPort) + "/status", { method: "GET" })
      .then((r) => (r.ok ? r.json() : Promise.reject(r.status)))
      .then((j) => sendResponse({ ok: true, status: j }))
      .catch(() => sendResponse({ ok: false }));
    return true; // async response
  }
  if (msg && msg.type === "settings") {
    chrome.storage.sync.get(DEFAULTS, (s) => sendResponse({ ok: true, settings: s }));
    return true;
  }
  if (msg && msg.type === "saveSettings") {
    chrome.storage.sync.set(msg.settings, () => {
      if (msg.settings.port) cachedPort = msg.settings.port;
      sendResponse({ ok: true });
    });
    return true;
  }
  return undefined;
});
