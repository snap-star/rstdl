// rstdl extension popup logic.

const DEFAULT_PORT = "4578";

const statusEl = document.getElementById("status");
const enabledEl = document.getElementById("enabled");
const urlEl = document.getElementById("url");
const addBtn = document.getElementById("add");
const extensionsEl = document.getElementById("extensions");
const browserNotifyEl = document.getElementById("browserNotify");
const portEl = document.getElementById("port");

function getHost(port) {
  return "http://127.0.0.1:" + (port || DEFAULT_PORT);
}

let cachedPort = DEFAULT_PORT;

async function refreshStatus() {
  try {
    const r = await fetch(getHost(cachedPort) + "/status", { method: "GET" });
    if (!r.ok) throw new Error(r.status);
    const j = await r.json();
    statusEl.className = "on";
    statusEl.textContent = `● rstdl ${j.version} running — ${j.items} item(s)`;
    addBtn.disabled = false;
  } catch (_) {
    statusEl.className = "off";
    statusEl.textContent = "● rstdl not running (start it first)";
    addBtn.disabled = true;
  }
}

chrome.runtime.sendMessage({ type: "settings" }, (res) => {
  if (res && res.ok) {
    const s = res.settings;
    enabledEl.checked = s.enabled;
    const modeInput = document.querySelector(`input[name="mode"][value="${s.mode}"]`);
    if (modeInput) {
      modeInput.checked = true;
    }
    extensionsEl.value = s.extensions;
    browserNotifyEl.checked = s.browserNotify;
    cachedPort = s.port || DEFAULT_PORT;
    portEl.value = cachedPort;
  }
});

function save() {
  // Only accept a numeric port in range; otherwise fall back and restore the
  // field so an invalid value never produces a bogus API URL.
  const rawPort = portEl.value.trim();
  const port =
    /^\d{1,5}$/.test(rawPort) && Number(rawPort) >= 1 && Number(rawPort) <= 65535
      ? rawPort
      : DEFAULT_PORT;
  portEl.value = port;
  const settings = {
    enabled: enabledEl.checked,
    mode: document.querySelector('input[name="mode"]:checked').value,
    extensions: extensionsEl.value,
    browserNotify: browserNotifyEl.checked,
    port,
  };
  cachedPort = settings.port;
  chrome.runtime.sendMessage({ type: "saveSettings", settings });
}

enabledEl.addEventListener("change", save);
browserNotifyEl.addEventListener("change", save);
document.querySelectorAll('input[name="mode"]').forEach((r) => r.addEventListener("change", save));
extensionsEl.addEventListener("change", save);
portEl.addEventListener("change", save);

addBtn.addEventListener("click", async () => {
  const url = urlEl.value.trim();
  if (!url) return;
  try {
    const torrent = url.startsWith("magnet:") || /\.torrent($|\?)/i.test(url);
    const endpoint = torrent ? "/torrent" : "/download";
    const payload = { url };
    const r = await fetch(getHost(cachedPort) + endpoint, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    const j = await r.json();
    if (j.ok) {
      urlEl.value = "";
      statusEl.className = "on";
      statusEl.textContent = `✓ sent to rstdl (id ${j.id})`;
    } else {
      statusEl.textContent = `✗ ${j.error || "failed"}`;
    }
  } catch (_) {
    statusEl.textContent = "✗ cannot reach rstdl";
  }
});

refreshStatus();
setInterval(refreshStatus, 3000);
