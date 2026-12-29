//! Built-in real browser automation tool backed by local Chrome/Chromium headless + persistent CDP.
//!
//! Zero extra Rust dependencies:
//! - Keeps one long-lived headless Chrome + CDP WebSocket bridge process per SPAVN session
//!   (over newline-delimited JSON stdio), so cookies, login state, localStorage, and open tabs
//!   persist across turns until `op: "close"` or `reset: true`.
//! - Subsequent calls (`click`, `fill`, `text`, `screenshot`, `eval_js`) can omit `url` to act on
//!   the currently open tab.
//! - Screenshots are attached straight to SPAVN's multimodal vision context.
//! - Falls back to one-shot Chrome `--headless=new` when `node`/`bun` is unavailable.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_WAIT_MS: u64 = 2000;
const MAX_WAIT_MS: u64 = 20_000;
const DEFAULT_TIMEOUT_SECS: u64 = 45;
const MAX_TEXT_CHARS: usize = 16_000;

/// Locate an installed Chromium/Chrome/Brave binary.
pub(crate) fn find_chrome_binary() -> Option<String> {
    if let Ok(env_bin) = std::env::var("SPAVN_CHROME_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() && Path::new(trimmed).exists() {
            return Some(trimmed.to_string());
        }
    }
    const CANDIDATES: &[&str] = &[
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];
    for c in CANDIDATES {
        if Path::new(c).exists() {
            return Some((*c).to_string());
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        let names: &[&str] = if cfg!(windows) {
            &["chrome.exe", "msedge.exe", "chromium.exe"]
        } else {
            &["google-chrome", "chromium", "chromium-browser"]
        };
        for dir in std::env::split_paths(&paths) {
            for name in names {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

/// Validates a browser URL: allows `http://` / `https://` (including `localhost` / `127.0.0.1`
/// for local dev servers), while blocking `file://`, `javascript:`, cloud metadata (`169.254.169.254`),
/// and non-loopback private LAN targets.
pub(crate) fn validate_browser_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(format!(
            "Browser error: only http:// and https:// URLs are allowed (got '{}').",
            trimmed
        ));
    }
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(b) = host_port.strip_prefix('[') {
        b.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let is_loopback = matches!(host, "localhost" | "127.0.0.1" | "::1");
    if !is_loopback && crate::guard::egress_is_blocked(trimmed) {
        return Err(format!(
            "Browser error: non-public address '{}' refused by egress policy.",
            trimmed
        ));
    }
    Ok(())
}

fn find_js_runtime() -> Option<&'static str> {
    ["node", "bun"].into_iter().find(|&bin| {
        Command::new(bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// Persistent CDP bridge: spawns one Chrome instance and serves newline-delimited JSON commands
/// on stdin/stdout, preserving cookies, login sessions, DOM, and localStorage across turns.
const PERSISTENT_CDP_DRIVER_JS: &str = r#"
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const readline = require("node:readline");

const chromePath = process.argv[1];
const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "spavn-browser-"));
let chrome = null;
let cdpPort = null;
let currentTargetId = null;
let ws = null;
let seq = 0;
const pending = new Map();
const consoleLogs = [];
const networkLog = new Map();
const networkOrder = [];

function pushBounded(arr, item, cap = 200) {
  arr.push(item);
  if (arr.length > cap) arr.splice(0, arr.length - cap);
}

function cleanup() {
  try { if (ws) ws.close(); } catch {}
  try { if (chrome) chrome.kill("SIGKILL"); } catch {}
  try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch {}
}
process.on("exit", cleanup);
process.on("SIGINT", () => { cleanup(); process.exit(0); });
process.on("SIGTERM", () => { cleanup(); process.exit(0); });

function send(method, params = {}) {
  return new Promise((res, rej) => {
    const id = ++seq;
    pending.set(id, { res, rej });
    ws.send(JSON.stringify({ id, method, params }));
  });
}

function isBlockedBrowserRequestUrl(raw) {
  if (!raw || typeof raw !== "string") return false;
  if (raw === "about:blank" || raw.startsWith("data:") || raw.startsWith("blob:")) return false;
  let u;
  try { u = new URL(raw); } catch { return true; }
  if (u.protocol !== "http:" && u.protocol !== "https:") return true;
  const h = u.hostname.replace(/^\[|\]$/g, "").replace(/\.+$/, "").toLowerCase();
  if (!h) return true;
  if (h === "localhost" || h === "127.0.0.1" || h === "::1" || h.endsWith(".localhost")) return false;
  if (h === "metadata.google.internal" || h.endsWith(".internal") || h.endsWith(".corp") || h.endsWith(".lan")) return true;
  const m = h.match(/^(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
  if (m) {
    const [a, b] = [Number(m[1]), Number(m[2])];
    if (a === 0 || a === 10 || (a === 169 && b === 254) || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 100 && b >= 64 && b < 128)) {
      return true;
    }
  }
  if (h.includes(":")) {
    if (h === "::" || h === "0:0:0:0:0:0:0:0") return true;
    if (/^fe[89ab][0-9a-f]:/.test(h) || /^f[cd][0-9a-f]{2}:/.test(h)) return true;
    const v4Hex = h.match(/^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/);
    if (v4Hex) {
      const hi = parseInt(v4Hex[1], 16);
      const a = (hi >> 8) & 0xff, b = hi & 0xff;
      if (a === 0 || a === 10 || (a === 169 && b === 254) || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 100 && b >= 64 && b < 128)) {
        return true;
      }
    }
    const v4Dot = h.match(/^::ffff:(\d+)\.(\d+)\.(\d+)\.(\d+)$/);
    if (v4Dot) {
      const [a, b] = [Number(v4Dot[1]), Number(v4Dot[2])];
      if (a === 0 || a === 10 || (a === 169 && b === 254) || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 100 && b >= 64 && b < 128)) {
        return true;
      }
    }
  }
  return false;
}

async function connectTarget(target) {
  if (!target || !target.webSocketDebuggerUrl) {
    throw new Error("No page target available in Chrome CDP");
  }
  if (ws) {
    try { ws.close(); } catch {}
    for (const [, p] of pending) p.rej(new Error("Target switched"));
    pending.clear();
  }
  currentTargetId = target.id || null;
  ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
  ws.onmessage = (ev) => {
    const msg = JSON.parse(typeof ev.data === "string" ? ev.data : ev.data.toString());
    if (msg.method === "Fetch.requestPaused" && msg.params && msg.params.requestId) {
      const reqUrl = msg.params.request && msg.params.request.url;
      if (isBlockedBrowserRequestUrl(reqUrl)) {
        send("Fetch.failRequest", { requestId: msg.params.requestId, errorReason: "AccessDenied" }).catch(() => {});
      } else {
        send("Fetch.continueRequest", { requestId: msg.params.requestId }).catch(() => {});
      }
      return;
    }
    if (msg.method === "Runtime.consoleAPICalled" && msg.params) {
      const text = (msg.params.args || []).map((a) => a.value !== undefined ? String(a.value) : (a.description || a.type || "")).join(" ");
      pushBounded(consoleLogs, { level: msg.params.type || "log", text });
      return;
    }
    if (msg.method === "Runtime.exceptionThrown" && msg.params && msg.params.exceptionDetails) {
      const d = msg.params.exceptionDetails;
      const text = d.exception?.description || d.text || "uncaught exception";
      pushBounded(consoleLogs, { level: "exception", text });
      return;
    }
    if (msg.method === "Network.requestWillBeSent" && msg.params) {
      const id = msg.params.requestId;
      const req = msg.params.request || {};
      networkLog.set(id, { method: req.method || "GET", url: req.url || "", type: msg.params.type || "", status: null, error: null });
      networkOrder.push(id);
      if (networkOrder.length > 200) {
        const dropId = networkOrder.shift();
        networkLog.delete(dropId);
      }
      return;
    }
    if (msg.method === "Network.responseReceived" && msg.params) {
      const rec = networkLog.get(msg.params.requestId);
      if (rec && msg.params.response) {
        rec.status = msg.params.response.status;
        if (!rec.type && msg.params.type) rec.type = msg.params.type;
      }
      return;
    }
    if (msg.method === "Network.loadingFailed" && msg.params) {
      const rec = networkLog.get(msg.params.requestId);
      if (rec) rec.error = msg.params.errorText || "failed";
      return;
    }
    if (msg.id && pending.has(msg.id)) {
      const { res, rej } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) rej(new Error(msg.error.message || JSON.stringify(msg.error)));
      else res(msg.result);
    }
  };
  await send("Page.enable");
  await send("Runtime.enable");
  await send("Network.enable").catch(() => {});
  await send("Fetch.enable", { patterns: [{ urlPattern: "*" }] });
}

async function listPageTargets() {
  const res = await fetch(`http://127.0.0.1:${cdpPort}/json/list`);
  const all = await res.json();
  return all.filter((t) => t.type === "page");
}

async function bootChrome() {
  const chromeArgs = [
    "--headless=new",
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "--window-size=1280,900",
    "about:blank",
  ];
  if (process.platform === "linux" && (process.env.SPAVN_CHROME_NO_SANDBOX === "1" || (typeof process.getuid === "function" && process.getuid() === 0))) {
    chromeArgs.splice(2, 0, "--no-sandbox");
  }
  chrome = spawn(chromePath, chromeArgs, { stdio: ["ignore", "ignore", "pipe"] });

  let wsUrl = null;
  const deadline = Date.now() + 15000;
  await new Promise((resolve, reject) => {
    let buf = "";
    const timer = setInterval(() => {
      if (Date.now() > deadline) { clearInterval(timer); reject(new Error("Timed out waiting for Chrome CDP")); }
    }, 200);
    chrome.stderr.on("data", (chunk) => {
      buf += chunk.toString();
      const m = buf.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (m) { wsUrl = m[1]; clearInterval(timer); resolve(); }
    });
    chrome.on("exit", (code) => {
      clearInterval(timer);
      if (!wsUrl) reject(new Error(`Chrome exited early (${code}): ${buf.slice(0, 300)}`));
    });
  });

  cdpPort = new URL(wsUrl).port;
  const targets = await listPageTargets();
  await connectTarget(targets[0]);
}

async function elementCenter(selector) {
  const sel = JSON.stringify(selector);
  const ev = await send("Runtime.evaluate", {
    expression: `(() => { const el = document.querySelector(${sel}); if (!el) throw new Error('selector not found: ' + ${sel}); el.scrollIntoView({block:'center', inline:'center'}); const r = el.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()`,
    returnByValue: true,
  });
  if (ev.exceptionDetails) {
    throw new Error(ev.exceptionDetails.exception?.description || ev.exceptionDetails.text || "element lookup failed");
  }
  return ev?.result?.value;
}

const KEY_DEFS = {
  enter: { key: "Enter", code: "Enter", keyCode: 13 },
  return: { key: "Enter", code: "Enter", keyCode: 13 },
  tab: { key: "Tab", code: "Tab", keyCode: 9 },
  escape: { key: "Escape", code: "Escape", keyCode: 27 },
  esc: { key: "Escape", code: "Escape", keyCode: 27 },
  backspace: { key: "Backspace", code: "Backspace", keyCode: 8 },
  space: { key: " ", code: "Space", keyCode: 32 },
  arrowup: { key: "ArrowUp", code: "ArrowUp", keyCode: 38 },
  arrowdown: { key: "ArrowDown", code: "ArrowDown", keyCode: 40 },
  arrowleft: { key: "ArrowLeft", code: "ArrowLeft", keyCode: 37 },
  arrowright: { key: "ArrowRight", code: "ArrowRight", keyCode: 39 },
};

async function handleReq(cfg) {
  if (cfg.op === "tabs") {
    const pages = await listPageTargets();
    return {
      ok: true,
      title: "",
      url: "",
      text: pages.map((p, i) => `${p.id === currentTargetId ? "*" : " "} [${i}] ${p.id} | ${p.title || "(untitled)"} | ${p.url}`).join("\n") || "(no tabs)",
    };
  }
  if (cfg.op === "new_tab") {
    const created = await send("Target.createTarget", { url: cfg.url || "about:blank" });
    const pages = await listPageTargets();
    const target = pages.find((p) => p.id === created.targetId) || pages[pages.length - 1];
    await connectTarget(target);
    if (cfg.url) await new Promise((r) => setTimeout(r, cfg.waitMs || 2000));
  } else if (cfg.op === "switch_tab") {
    const pages = await listPageTargets();
    const key = String(cfg.targetId || cfg.selector || "");
    const idx = Number.isInteger(Number(key)) && key !== "" ? Number(key) : -1;
    const target = (idx >= 0 && pages[idx]) || pages.find((p) => p.id === key || p.id.startsWith(key) || p.url.includes(key));
    if (!target) throw new Error(`tab not found: ${key}`);
    await connectTarget(target);
  } else if (cfg.op === "close_tab") {
    const pages = await listPageTargets();
    const key = String(cfg.targetId || currentTargetId || "");
    const target = pages.find((p) => p.id === key || p.id.startsWith(key));
    if (!target) throw new Error(`tab not found: ${key}`);
    await fetch(`http://127.0.0.1:${cdpPort}/json/close/${target.id}`);
    const left = await listPageTargets();
    if (left.length && target.id === currentTargetId) await connectTarget(left[0]);
    return { ok: true, title: "", url: left[0]?.url || "", text: `Closed tab ${target.id}` };
  }

  if (cfg.width && cfg.height) {
    await send("Emulation.setDeviceMetricsOverride", {
      width: cfg.width, height: cfg.height, deviceScaleFactor: 1, mobile: false,
    });
  }
  if (cfg.url && cfg.op !== "new_tab") {
    await send("Page.navigate", { url: cfg.url });
    await new Promise((r) => setTimeout(r, cfg.waitMs || 2000));
  }
  if (cfg.fill && cfg.fill.selector) {
    const sel = JSON.stringify(cfg.fill.selector);
    const val = JSON.stringify(String(cfg.fill.value ?? ""));
    const ev = await send("Runtime.evaluate", {
      expression: `(() => { const el = document.querySelector(${sel}); if (!el) throw new Error('selector not found: ' + ${sel}); el.focus(); el.value = ${val}; el.dispatchEvent(new Event('input', {bubbles:true})); el.dispatchEvent(new Event('change', {bubbles:true})); return true; })()`,
      returnByValue: true,
    });
    if (ev.exceptionDetails) {
      throw new Error(ev.exceptionDetails.exception?.description || ev.exceptionDetails.text || "fill failed");
    }
  }
  if (cfg.click) {
    const sel = JSON.stringify(cfg.click);
    const ev = await send("Runtime.evaluate", {
      expression: `(() => { const el = document.querySelector(${sel}); if (!el) throw new Error('selector not found: ' + ${sel}); el.click(); return true; })()`,
      returnByValue: true,
    });
    if (ev.exceptionDetails) {
      throw new Error(ev.exceptionDetails.exception?.description || ev.exceptionDetails.text || "click failed");
    }
    await new Promise((r) => setTimeout(r, Math.min(cfg.waitMs || 1500, 2000)));
  }

  if (cfg.op === "hover") {
    if (!cfg.selector) throw new Error("hover requires selector");
    const pt = await elementCenter(cfg.selector);
    await send("Input.dispatchMouseEvent", { type: "mouseMoved", x: pt.x, y: pt.y });
  } else if (cfg.op === "type") {
    if (cfg.selector) {
      const sel = JSON.stringify(cfg.selector);
      await send("Runtime.evaluate", {
        expression: `(() => { const el = document.querySelector(${sel}); if (!el) throw new Error('selector not found: ' + ${sel}); el.focus(); })()`,
        returnByValue: true,
      });
    }
    await send("Input.insertText", { text: String(cfg.text || "") });
  } else if (cfg.op === "press_key") {
    const rawKey = String(cfg.key || "Enter");
    const def = KEY_DEFS[rawKey.toLowerCase()] || { key: rawKey, code: rawKey, keyCode: rawKey.charCodeAt(0) || 0 };
    await send("Input.dispatchKeyEvent", { type: "keyDown", key: def.key, code: def.code, windowsVirtualKeyCode: def.keyCode });
    await send("Input.dispatchKeyEvent", { type: "keyUp", key: def.key, code: def.code, windowsVirtualKeyCode: def.keyCode });
  } else if (cfg.op === "select") {
    if (!cfg.selector) throw new Error("select requires selector");
    const sel = JSON.stringify(cfg.selector);
    const val = JSON.stringify(String(cfg.text ?? cfg.fill?.value ?? ""));
    const ev = await send("Runtime.evaluate", {
      expression: `(() => { const el = document.querySelector(${sel}); if (!el) throw new Error('selector not found: ' + ${sel}); const opt = Array.from(el.options || []).find(o => o.value === ${val} || o.text.trim() === ${val}); if (!opt) throw new Error('option not found: ' + ${val}); el.value = opt.value; el.dispatchEvent(new Event('input', {bubbles:true})); el.dispatchEvent(new Event('change', {bubbles:true})); return opt.value; })()`,
      returnByValue: true,
    });
    if (ev.exceptionDetails) throw new Error(ev.exceptionDetails.exception?.description || ev.exceptionDetails.text || "select failed");
  } else if (cfg.op === "wait_for") {
    const deadline = Date.now() + Math.min(cfg.waitMs || 5000, 20000);
    const sel = cfg.selector ? JSON.stringify(cfg.selector) : null;
    const txt = cfg.text ? JSON.stringify(cfg.text) : null;
    if (!sel && !txt) throw new Error("wait_for requires selector or text");
    let matched = false;
    while (Date.now() < deadline) {
      const expr = sel
        ? `Boolean(document.querySelector(${sel}))`
        : `Boolean(document.body && document.body.innerText.includes(${txt}))`;
      const ev = await send("Runtime.evaluate", { expression: expr, returnByValue: true });
      if (ev?.result?.value === true) { matched = true; break; }
      await new Promise((r) => setTimeout(r, 150));
    }
    if (!matched) throw new Error(`wait_for timed out waiting for ${cfg.selector || cfg.text}`);
  }

  const meta = await send("Runtime.evaluate", {
    expression: `({ title: document.title, url: location.href })`,
    returnByValue: true,
  });
  const out = {
    ok: true,
    title: meta?.result?.value?.title || "",
    url: meta?.result?.value?.url || cfg.url || "",
  };

  if (cfg.op === "eval_js" && cfg.script) {
    const ev = await send("Runtime.evaluate", {
      expression: cfg.script,
      awaitPromise: true,
      returnByValue: true,
    });
    if (ev.exceptionDetails) {
      out.ok = false;
      out.error = ev.exceptionDetails.exception?.description || ev.exceptionDetails.text || "JS error";
    } else {
      out.result = ev?.result?.value;
    }
  } else if (cfg.op === "screenshot") {
    const shot = await send("Page.captureScreenshot", { format: "png" });
    out.screenshot_b64 = shot.data;
  } else if (cfg.op === "console") {
    const lines = consoleLogs.map((l) => `[${l.level}] ${l.text}`);
    if (cfg.clear) consoleLogs.length = 0;
    out.text = lines.join("\n") || "(no console messages)";
  } else if (cfg.op === "network") {
    const rows = networkOrder
      .map((id) => networkLog.get(id))
      .filter(Boolean)
      .filter((r) => !cfg.failedOnly || r.error || (r.status !== null && r.status >= 400))
      .map((r) => `${r.method} ${r.status ?? (r.error ? "ERR:" + r.error : "pending")} ${r.type || "-"} ${r.url}`);
    if (cfg.clear) { networkOrder.length = 0; networkLog.clear(); }
    out.text = rows.join("\n") || "(no network requests)";
  } else if (cfg.op === "a11y" || cfg.op === "snapshot") {
    let lines = [];
    try {
      await send("Accessibility.enable").catch(() => {});
      const ax = await send("Accessibility.getFullAXTree", { maxDepth: 8 });
      const interesting = new Set(["button", "link", "textbox", "searchbox", "checkbox", "radio", "combobox", "heading", "tab", "menuitem", "switch", "slider", "dialog", "alert"]);
      for (const n of (ax.nodes || [])) {
        if (n.ignored) continue;
        const role = String(n.role?.value || "").toLowerCase();
        const name = String(n.name?.value || "").trim();
        const val = n.value?.value !== undefined ? String(n.value.value) : "";
        if ((interesting.has(role) || name) && (name || val)) {
          lines.push(`[${role}] ${JSON.stringify(name)}${val ? " value=" + JSON.stringify(val) : ""}`);
          if (lines.length >= 160) break;
        }
      }
    } catch {}
    const domHints = await send("Runtime.evaluate", {
      expression: `(() => Array.from(document.querySelectorAll('a,button,input,select,textarea,[role]')).slice(0,60).map(el => { const tag = el.tagName.toLowerCase(); const id = el.id ? '#'+el.id : ''; const tid = el.getAttribute('data-testid') ? '[data-testid="'+el.getAttribute('data-testid')+'"]' : ''; const nm = el.getAttribute('name') ? '[name="'+el.getAttribute('name')+'"]' : ''; const txt = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('placeholder') || '').trim().slice(0,60); return tag + (id || tid || nm) + (txt ? ' :: ' + txt : ''); }).join('\\n'))()`,
      returnByValue: true,
    });
    const domStr = String(domHints?.result?.value || "");
    out.text = (lines.length ? "Accessibility tree:\n" + lines.join("\n") : "") + (domStr ? "\n\nInteractive selectors:\n" + domStr : "");
  } else {
    const selExpr = cfg.selector
      ? `(() => { const el = document.querySelector(${JSON.stringify(cfg.selector)}); return el ? el.innerText : ''; })()`
      : `(document.body ? document.body.innerText : document.documentElement.innerText || '')`;
    const txt = await send("Runtime.evaluate", { expression: selExpr, returnByValue: true });
    out.text = String(txt?.result?.value || "");
  }
  return out;
}

(async () => {
  await bootChrome();
  process.stdout.write(JSON.stringify({ ready: true }) + "\n");
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  rl.on("line", async (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    try {
      const cfg = JSON.parse(trimmed);
      const res = await handleReq(cfg);
      process.stdout.write(JSON.stringify(res) + "\n");
    } catch (e) {
      process.stdout.write(JSON.stringify({ ok: false, error: String(e && e.message ? e.message : e) }) + "\n");
    }
  });
  rl.on("close", () => { cleanup(); process.exit(0); });
})().catch((e) => {
  process.stdout.write(JSON.stringify({ ready: false, error: String(e && e.message ? e.message : e) }) + "\n");
  cleanup();
  process.exit(1);
});
"#;

struct BrowserSession {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Option<String>>,
    has_page: bool,
}

impl BrowserSession {
    fn spawn(js_bin: &str, chrome: &str) -> Result<Self, String> {
        let mut cmd = Command::new(js_bin);
        cmd.args(["-e", PERSISTENT_CDP_DRIVER_JS, chrome])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start browser CDP bridge: {}", e))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to attach browser bridge stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to attach browser bridge stdout".to_string())?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Some(line.clone())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Some(ready_line)) => {
                let v: Value = serde_json::from_str(&ready_line).unwrap_or(Value::Null);
                if v.get("ready").and_then(|r| r.as_bool()) == Some(true) {
                    Ok(Self {
                        child,
                        stdin,
                        rx,
                        has_page: false,
                    })
                } else {
                    let err = v
                        .get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("Chrome CDP startup failed");
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(format!("Browser startup error: {}", err))
                }
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                Err("Browser startup timed out waiting for Chrome CDP.".to_string())
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Closes the bridge gracefully so its `rl.on("close")` cleanup kills the headless Chrome
    /// it spawned. A bare SIGKILL skips that handler and orphans an invisible Chrome that then
    /// swallows every `open <url>` LaunchServices routes to the same bundle id.
    fn kill(self) {
        let Self {
            mut child, stdin, ..
        } = self;
        drop(stdin);
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        while std::time::Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

static BROWSER_SESSION: Mutex<Option<BrowserSession>> = Mutex::new(None);

/// Terminates any persistent headless browser session cleanly on process exit.
pub fn shutdown_browser() {
    if let Ok(mut guard) = BROWSER_SESSION.lock() {
        if let Some(sess) = guard.take() {
            sess.kill();
        }
    }
}

fn run_chrome_direct_screenshot(
    chrome: &str,
    url: &str,
    width: u32,
    height: u32,
    wait_ms: u64,
) -> Result<Vec<u8>, String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("spavn_shot_{}.png", nonce));
    let out = Command::new(chrome)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            "--hide-scrollbars",
            &format!("--window-size={},{}", width, height),
            &format!("--virtual-time-budget={}", wait_ms),
            &format!("--screenshot={}", tmp.display()),
            url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to launch Chrome: {}", e))?;
    let bytes = fs::read(&tmp);
    let _ = fs::remove_file(&tmp);
    match bytes {
        Ok(b) if !b.is_empty() => Ok(b),
        _ => Err(format!(
            "Chrome screenshot failed (status {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        )),
    }
}

fn run_chrome_direct_dump_dom(chrome: &str, url: &str, wait_ms: u64) -> Result<String, String> {
    let out = Command::new(chrome)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            &format!("--virtual-time-budget={}", wait_ms),
            "--dump-dom",
            url,
        ])
        .output()
        .map_err(|e| format!("Failed to launch Chrome: {}", e))?;
    if !out.status.success() && out.stdout.is_empty() {
        return Err(format!(
            "Chrome --dump-dom failed (status {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    let html = String::from_utf8_lossy(&out.stdout);
    let text = super::web::strip_html_to_clean_text(&html);
    Ok(text.chars().take(MAX_TEXT_CHARS).collect())
}

pub(crate) fn exec_browser(ctx: &mut ToolContext, args: &Value) -> String {
    let op = get_str_alias(args, &["op", "action"])
        .trim()
        .to_ascii_lowercase();
    let op = if op.is_empty() { "open" } else { op.as_str() };
    let reset = args.get("reset").and_then(|v| v.as_bool()).unwrap_or(false);

    if op == "close" {
        let mut guard = match BROWSER_SESSION.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(old) = guard.take() {
            old.kill();
            return "[browser] Persistent session closed.".to_string();
        }
        return "[browser] No active browser session.".to_string();
    }

    let raw_url = get_str_alias(args, &["url", "target"]).trim();
    let url_opt = if raw_url.is_empty() {
        None
    } else {
        if let Err(e) = validate_browser_url(raw_url) {
            return e;
        }
        Some(raw_url)
    };

    let Some(chrome) = find_chrome_binary() else {
        return "Browser error: Chrome/Chromium not found. Install Google Chrome or set SPAVN_CHROME_BIN.".to_string();
    };
    let width = args
        .get("width")
        .and_then(|v| v.as_u64())
        .unwrap_or(1280)
        .clamp(320, 2560) as u32;
    let height = args
        .get("height")
        .and_then(|v| v.as_u64())
        .unwrap_or(900)
        .clamp(320, 2560) as u32;
    let wait_ms = args
        .get("wait_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_WAIT_MS)
        .clamp(200, MAX_WAIT_MS);
    let selector = args
        .get("selector")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let click = args
        .get("click")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fill = args.get("fill").filter(|v| v.is_object());
    let script = args
        .get("script")
        .or_else(|| args.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let text_arg = args
        .get("text")
        .or_else(|| args.get("value"))
        .and_then(|v| v.as_str());
    let key_arg = args.get("key").and_then(|v| v.as_str());
    let target_id = args
        .get("target_id")
        .or_else(|| args.get("tab"))
        .and_then(|v| v.as_str());
    let clear = args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);
    let failed_only = args
        .get("failed_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if ctx.access == AccessMode::Safe
        && !prompt_user_approval(
            ctx,
            &format!("Browser ({})", op),
            url_opt.unwrap_or("(current tab)"),
        )
    {
        return "User rejected browser call in SAFE mode.".to_string();
    }

    // Prefer persistent CDP session when `node` or `bun` is installed (keeps cookies/login/DOM).
    if let Some(js_bin) = find_js_runtime() {
        let mut guard = match BROWSER_SESSION.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if reset {
            if let Some(old) = guard.take() {
                old.kill();
            }
        }
        let needs_spawn = if let Some(s) = guard.as_mut() {
            if s.is_alive() {
                false
            } else {
                if let Some(old) = guard.take() {
                    old.kill();
                }
                true
            }
        } else {
            true
        };
        if needs_spawn {
            if op == "tabs" {
                return "[browser] No active browser session (no open tabs).".to_string();
            }
            if url_opt.is_none() && op != "new_tab" {
                return "Browser error: no tab is open yet — provide `url` on the first call."
                    .to_string();
            }
            match BrowserSession::spawn(js_bin, &chrome) {
                Ok(s) => *guard = Some(s),
                Err(e) => return e,
            }
        } else if url_opt.is_none()
            && !matches!(op, "tabs" | "new_tab" | "switch_tab" | "close_tab")
            && !guard.as_ref().map(|s| s.has_page).unwrap_or(false)
        {
            return "Browser error: no page loaded yet — provide `url` first.".to_string();
        }

        let payload = format!(
            "{}\n",
            json!({
                "url": url_opt,
                "op": op,
                "width": width,
                "height": height,
                "waitMs": wait_ms,
                "selector": selector,
                "click": click,
                "fill": fill,
                "script": script,
                "text": text_arg,
                "key": key_arg,
                "targetId": target_id,
                "clear": clear,
                "failedOnly": failed_only,
            })
        );
        let write_res = {
            let Some(s) = guard.as_mut() else {
                return "Browser CDP error: session unavailable".to_string();
            };
            s.stdin
                .write_all(payload.as_bytes())
                .and_then(|_| s.stdin.flush())
        };
        if let Err(e) = write_res {
            if let Some(old) = guard.take() {
                old.kill();
            }
            return format!("Browser CDP write error: {}", e);
        }
        let recv = {
            let Some(s) = guard.as_ref() else {
                return "Browser CDP error: session unavailable".to_string();
            };
            s.rx.recv_timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        };
        return match recv {
            Ok(Some(line)) => {
                let parsed: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(e) => return format!("Browser CDP JSON error: {}", e),
                };
                if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                    let err = parsed
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown CDP error");
                    return format!("Browser error: {}", err);
                }
                if url_opt.is_some() {
                    if let Some(s) = guard.as_mut() {
                        s.has_page = true;
                    }
                }
                let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let final_url = parsed
                    .get("url")
                    .and_then(|v| v.as_str())
                    .or(url_opt)
                    .unwrap_or("");
                if let Some(b64) = parsed.get("screenshot_b64").and_then(|v| v.as_str()) {
                    let approx_kb = ((b64.len() * 3 / 4) as f64 / 1024.0).max(0.1);
                    let drag_img = crate::router::DraggedImage {
                        raw_span: final_url.to_string(),
                        path: final_url.to_string(),
                        filename: "browser-screenshot.png".to_string(),
                        mime: "image/png",
                        size_bytes: b64.len() * 3 / 4,
                        base64: b64.to_string(),
                    };
                    crate::hud::render_inline_image_preview(&drag_img);
                    crate::router::register_read_image(final_url, drag_img);
                    return format!(
                        "[SPAVN Vision Image Loaded: {} (image/png, ~{:.1} KB, {}x{}, title: '{}') — browser screenshot attached to your visual context]",
                        final_url, approx_kb, width, height, title
                    );
                }
                if op == "eval_js" {
                    let res = parsed.get("result").cloned().unwrap_or(Value::Null);
                    return format!(
                        "Title: {}\nURL: {}\nResult:\n{}",
                        title,
                        final_url,
                        serde_json::to_string_pretty(&res)
                            .unwrap_or_else(|_| res.to_string())
                            .chars()
                            .take(MAX_TEXT_CHARS)
                            .collect::<String>()
                    );
                }
                let text: String = parsed
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(MAX_TEXT_CHARS)
                    .collect();
                format!("Title: {}\nURL: {}\n\n{}", title, final_url, text)
            }
            Ok(None) => {
                if let Some(old) = guard.take() {
                    old.kill();
                }
                "Browser error: Chrome CDP session exited unexpectedly (next call will start a fresh session).".to_string()
            }
            Err(_) => {
                if let Some(old) = guard.take() {
                    old.kill();
                }
                format!(
                    "Browser timeout after {}s: Chrome session killed (next call will start fresh).",
                    DEFAULT_TIMEOUT_SECS
                )
            }
        };
    }

    // One-shot Chrome fallback when neither `node` nor `bun` is available.
    let Some(url) = url_opt else {
        return "Browser error: `url` is required when `node`/`bun` is unavailable for persistent CDP.".to_string();
    };
    if op == "screenshot" {
        return match run_chrome_direct_screenshot(&chrome, url, width, height, wait_ms) {
            Ok(bytes) => {
                let kb = (bytes.len() as f64 / 1024.0).max(0.1);
                let b64 = crate::router::base64_encode_bytes(&bytes);
                let drag_img = crate::router::DraggedImage {
                    raw_span: url.to_string(),
                    path: url.to_string(),
                    filename: "browser-screenshot.png".to_string(),
                    mime: "image/png",
                    size_bytes: bytes.len(),
                    base64: b64,
                };
                crate::hud::render_inline_image_preview(&drag_img);
                crate::router::register_read_image(url, drag_img);
                format!(
                    "[SPAVN Vision Image Loaded: {} (image/png, {:.1} KB, {}x{}) — browser screenshot attached to your visual context]",
                    url, kb, width, height
                )
            }
            Err(e) => e,
        };
    }
    match run_chrome_direct_dump_dom(&chrome, url, wait_ms) {
        Ok(text) => format!("URL: {}\n\n{}", url, text),
        Err(e) => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_url_validation_allows_public_and_localhost_and_blocks_metadata_and_file() {
        assert!(validate_browser_url("https://example.com").is_ok());
        assert!(validate_browser_url("http://localhost:3000/app").is_ok());
        assert!(validate_browser_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_browser_url("file:///etc/passwd").is_err());
        assert!(validate_browser_url("http://169.254.169.254/latest/meta-data/").is_err());
    }

    #[test]
    fn cdp_driver_enforces_fetch_ssrf_guard_and_clears_boot_timer() {
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Fetch.enable"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Fetch.requestPaused"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Fetch.failRequest"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("isBlockedBrowserRequestUrl"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("clearInterval(timer); resolve();"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Accessibility.getFullAXTree"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Network.requestWillBeSent"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Runtime.consoleAPICalled"));
        assert!(PERSISTENT_CDP_DRIVER_JS.contains("Target.createTarget"));
        assert!(!PERSISTENT_CDP_DRIVER_JS.contains(
            r#""--disable-gpu",
    "--no-sandbox","#
        ));
        shutdown_browser();
        assert!(BROWSER_SESSION.lock().unwrap().is_none());
    }

    #[test]
    fn cdp_ssrf_guard_blocks_ipv4_mapped_ipv6_and_allows_fc_fd_public_domains() {
        let has_node = Command::new("node")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_node {
            return;
        }
        let start = PERSISTENT_CDP_DRIVER_JS
            .find("function isBlockedBrowserRequestUrl")
            .expect("guard function present");
        let end = PERSISTENT_CDP_DRIVER_JS
            .find("async function bootChrome()")
            .expect("bootChrome present");
        let fn_src = &PERSISTENT_CDP_DRIVER_JS[start..end];
        let script = format!(
            "{fn_src}\nconst cases = [\n  ['https://fdroid.org/', false],\n  ['https://fcdn.example.com/a.js', false],\n  ['http://localhost:3000/', false],\n  ['http://[::ffff:169.254.169.254]/latest/meta-data/', true],\n  ['http://[::ffff:10.0.0.1]/', true],\n  ['http://[::ffff:172.16.0.1]/', true],\n  ['http://[::ffff:192.168.1.1]/', true],\n  ['http://[::ffff:100.64.0.1]/', true],\n  ['http://[::ffff:0.0.0.1]/', true],\n  ['http://[::]/', true],\n  ['http://[fd00::1]/', true],\n  ['http://[fe80::1]/', true],\n  ['http://[fe90::1]/', true],\n  ['http://[febf::1]/', true],\n  ['http://[fc00::1]/', true],\n];\nfor (const [u, expected] of cases) {{\n  const got = isBlockedBrowserRequestUrl(u);\n  if (got !== expected) {{\n    console.error('FAIL', u, 'expected', expected, 'got', got);\n    process.exit(1);\n  }}\n}}\nconsole.log('OK');\n"
        );
        let out = Command::new("node")
            .args(["-e", &script])
            .output()
            .expect("run node");
        assert!(
            out.status.success(),
            "cdp ssrf test failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
