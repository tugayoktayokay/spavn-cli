//! Persistent JS/TS extension worker (Bun/Node).
//!
//! One long-lived worker process per trusted project root loads every
//! `.spavn/extensions/*` and `.spavn/hooks/{pre,post,compacting}/*`
//! JS/TS module once, keeps module state, exposes `pi.registerTool` /
//! `pi.registerCommand`, and handles `tool_call`, `tool_result`,
//! `session.compacting`, `tool_execute` and `command_execute` requests over
//! newline-delimited JSON on stdin/stdout.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const WORKER_TIMEOUT: Duration = Duration::from_secs(10);

const WORKER_JS: &str = r#"
import fs from "node:fs";
import readline from "node:readline";
import { pathToFileURL } from "node:url";

const realOut = process.stdout;
const realErr = process.stderr;
const log = (...a) => realErr.write(a.map(String).join(" ") + "\n");
console.log = log; console.info = log; console.warn = log; console.error = log; console.debug = log;

const extPaths = process.argv.slice(2);
function rawOf(x) { return x && x.__schema ? x.__schema : x; }
function makeSchema(obj) {
  const s = { __schema: obj };
  s.describe = (d) => { obj.description = d; return s; };
  s.optional = () => { obj.required = false; return s; };
  s.default = (v) => { obj.default = v; obj.required = false; return s; };
  s.int = () => { if (obj.type === "number") obj.type = "integer"; return s; };
  s.min = (n) => { if (obj.type === "string") obj.minLength = n; else if (obj.type === "array") obj.minItems = n; else obj.minimum = n; return s; };
  s.max = (n) => { if (obj.type === "string") obj.maxLength = n; else if (obj.type === "array") obj.maxItems = n; else obj.maximum = n; return s; };
  s.length = (n) => { s.min(n); s.max(n); return s; };
  s.regex = (r) => { obj.pattern = r instanceof RegExp ? r.source : String(r); return s; };
  s.nullable = () => {
    if (typeof obj.type === "string") obj.type = [obj.type, "null"];
    else obj.anyOf = [...(obj.anyOf || []), { type: "null" }];
    return s;
  };
  s.nullish = () => s.optional().nullable();
  return s;
}
const z = {
  string: () => makeSchema({ type: "string" }),
  number: () => makeSchema({ type: "number" }),
  integer: () => makeSchema({ type: "integer" }),
  boolean: () => makeSchema({ type: "boolean" }),
  null: () => makeSchema({ type: "null" }),
  any: () => makeSchema({}),
  unknown: () => makeSchema({}),
  never: () => makeSchema({ not: {} }),
  array: (item) => makeSchema({ type: "array", items: item && item.__schema ? rawOf(item) : { type: "string" } }),
  tuple: (items = []) => makeSchema({ type: "array", prefixItems: items.map(rawOf) }),
  object: (shape = {}) => {
    const props = {};
    const req = [];
    for (const [k, v] of Object.entries(shape)) {
      props[k] = v && v.__schema ? rawOf(v) : {};
      if (!(v && v.__schema && v.__schema.required === false)) req.push(k);
    }
    return makeSchema({ type: "object", properties: props, required: req });
  },
  enum: (vals) => makeSchema({ type: "string", enum: vals }),
  literal: (v) => makeSchema({ const: v }),
  union: (list = []) => makeSchema({ anyOf: list.map(rawOf) }),
  discriminatedUnion: (_key, list = []) => makeSchema({ anyOf: list.map(rawOf) }),
  intersection: (a, b) => makeSchema({ allOf: [rawOf(a), rawOf(b)] }),
  record: (v) => makeSchema({ type: "object", additionalProperties: v ? rawOf(v) : true }),
  optional: (s) => s.optional(),
  nullable: (s) => s.nullable(),
};
function toJsonSchema(s) {
  if (!s) return { type: "object", properties: {} };
  const raw = rawOf(s);
  const out = {};
  for (const [k, v] of Object.entries(raw)) {
    if (k === "required" && typeof v === "boolean") continue;
    if (k === "properties" && v && typeof v === "object") {
      out[k] = {};
      for (const [pk, pv] of Object.entries(v)) out[k][pk] = toJsonSchema(pv);
    } else if (k === "items" && v && typeof v === "object") {
      out[k] = toJsonSchema(v);
    } else if ((k === "anyOf" || k === "oneOf" || k === "allOf" || k === "prefixItems") && Array.isArray(v)) {
      out[k] = v.map((item) => toJsonSchema(item));
    } else if (k === "additionalProperties" && v && typeof v === "object") {
      out[k] = toJsonSchema(v);
    } else out[k] = v;
  }
  return out;
}
function textResult(res) {
  if (res == null) return "";
  if (typeof res === "string") return res;
  const content = res.content ?? res;
  if (Array.isArray(content)) return content.map((c) => (c && typeof c.text === "string" ? c.text : JSON.stringify(c))).join("\n");
  if (typeof content === "string") return content;
  if (res.text && typeof res.text === "string") return res.text;
  return JSON.stringify(res);
}

const handlers = [];
const tools = [];
const commands = [];
const sentMessages = [];
const appendedEntries = [];
let activeTools = null;
function extLog(level, args) {
  try {
    realErr.write(`[extension ${level}] ${args.map((a) => (typeof a === "string" ? a : JSON.stringify(a))).join(" ")}\n`);
  } catch {}
}
const pendingUi = new Map();
let uiSeq = 0;
function requestUi(kind, payload) {
  return new Promise((resolve) => {
    const id = ++uiSeq;
    pendingUi.set(id, resolve);
    realOut.write(JSON.stringify({ __spavn_ui_request: { id, kind, ...(payload || {}) } }) + "\n");
  });
}
const eventListeners = new Map();
const widgets = new Map();
let uiStatusText = "";
const eventsBus = {
  on(channel, fn) {
    if (typeof fn !== "function") return () => {};
    const list = eventListeners.get(channel) || [];
    list.push(fn);
    eventListeners.set(channel, list);
    return () => eventsBus.off(channel, fn);
  },
  off(channel, fn) {
    const list = eventListeners.get(channel);
    if (!list) return;
    eventListeners.set(channel, list.filter((f) => f !== fn));
  },
  async emit(channel, data) {
    const list = eventListeners.get(channel) || [];
    for (const fn of [...list]) {
      await fn(data);
    }
  },
};
const ui = {
  notify(message, type) { extLog(type || "notify", [message]); },
  setStatus(keyOrMsg, text) {
    uiStatusText = text !== undefined ? `${keyOrMsg}: ${text}` : String(keyOrMsg || "");
    extLog("status", [uiStatusText]);
  },
  setWidget(id, lines) {
    if (lines == null) widgets.delete(String(id));
    else widgets.set(String(id), Array.isArray(lines) ? lines.map(String) : [String(lines)]);
  },
  setTitle(title) { extLog("title", [title]); },
  confirm: async (message) => !!(await requestUi("confirm", { message: String(message || "") })),
  select: async (message, options) => await requestUi("select", {
    message: String(message || ""),
    options: Array.isArray(options) ? options : (options && Array.isArray(options.options) ? options.options : []),
  }),
  input: async (message, opts) => await requestUi("input", {
    message: String(message || ""),
    placeholder: opts && typeof opts.placeholder === "string" ? opts.placeholder : "",
  }),
};
const pi = {
  on(event, fn) { if (typeof fn === "function") handlers.push([event, fn]); },
  events: eventsBus,
  logger: {
    info(...args) { extLog("info", args); },
    warn(...args) { extLog("warn", args); },
    error(...args) { extLog("error", args); },
    debug(...args) { extLog("debug", args); },
  },
  getActiveTools() { return tools.filter((t) => !activeTools || activeTools.has(t.name)).map((t) => t.name); },
  getAllTools() { return tools.map((t) => ({ name: t.name, description: t.description, parameters: t.parameters })); },
  setActiveTools(names) { activeTools = Array.isArray(names) ? new Set(names.map(String)) : null; },
  registerTool(def) {
    if (def && typeof def.name === "string" && typeof def.execute === "function") {
      tools.push({ name: def.name, description: def.description || "", parameters: toJsonSchema(def.parameters), execute: def.execute });
    }
  },
  registerCommand(name, def) { commands.push({ name, description: (def && def.description) || "", handler: def && def.handler }); },
  sendMessage(message) {
    const text = textResult(message);
    if (text && text.trim()) sentMessages.push(text);
    return true;
  },
  appendEntry(entry) { appendedEntries.push(entry); return true; },
  exec: async (cmd, args = [], opts = {}) => {
    const { execFile } = await import("node:child_process");
    return await new Promise((resolve) => {
      execFile(cmd, Array.isArray(args) ? args : [], { cwd: opts.cwd || process.cwd(), timeout: opts.timeout || 30000 }, (err, stdout, stderr) => {
        resolve({ code: err && typeof err.code === "number" ? err.code : (err ? 1 : 0), stdout: String(stdout || ""), stderr: String(stderr || "") });
      });
    });
  },
  zod: z,
  typebox: { Type: {
    Object: (o) => z.object(o), String: () => z.string(), Number: () => z.number(), Boolean: () => z.boolean(),
    Array: (a) => z.array(a), Optional: (s) => s.optional(), Union: (list) => z.union(list),
    Literal: (v) => z.literal(v), Record: (k, v) => z.record(v ?? k), Tuple: (items) => z.tuple(items),
    Intersect: (list) => makeSchema({ allOf: (list || []).map(rawOf) }), Any: () => z.any(), Null: () => z.null()
  } },
  arktype: z,
};
pi.pi = pi;

for (const p of extPaths) {
  try {
    const mod = await import(pathToFileURL(p).href);
    const factory = mod.default ?? mod.hook ?? mod;
    if (typeof factory === "function") await factory(pi);
  } catch (e) {
    realOut.write(JSON.stringify({ __error: "extension load failed: " + String((e && e.stack) || e) }) + "\n");
    process.exit(2);
  }
}

async function handle(payload) {
  payload = payload || {};
  payload.type = payload.event;
  if (payload.event === "__introspect__") {
    return { tools: tools.map((t) => ({ name: t.name, description: t.description, parameters: t.parameters })), commands: commands.map((c) => ({ name: c.name, description: c.description })) };
  }
  if (payload.event === "tool_execute") {
    const tool = tools.find((t) => t.name === payload.tool);
    if (!tool || (activeTools && !activeTools.has(tool.name))) return { unknown_tool: true };
    const res = await tool.execute(String(payload.tool_call_id || "ext-call"), payload.args && typeof payload.args === "object" ? payload.args : {}, new AbortController().signal, () => {}, { cwd: payload.cwd, hasUI: false, ui });
    return { output: textResult(res) };
  }
  if (payload.event === "command_execute") {
    const cmd = commands.find((c) => c.name === payload.command);
    if (!cmd || typeof cmd.handler !== "function") return { unknown_command: true };
    const res = await cmd.handler(String(payload.args || ""), { cwd: payload.cwd, hasUI: false, ui });
    return { output: textResult(res) };
  }
  let block = false, reason = "", input = null, content = null, context = null;
  const contexts = [];
  for (const [ev, fn] of handlers) {
    if (ev !== payload.event && ev !== "*") continue;
    const res = await fn(payload, { cwd: payload.cwd, hasUI: false, ui });
    if (res == null) continue;
    if (typeof res === "string") { contexts.push(res); continue; }
    if (res.block === true) { block = true; if (res.reason) reason = String(res.reason); }
    if (res.input && typeof res.input === "object") input = res.input;
    for (const k of ["additionalContext", "additional_context"]) if (typeof res[k] === "string" && res[k].trim()) contexts.push(res[k]);
    if (typeof res.content === "string") content = res.content;
    if (res.context !== undefined) context = Array.isArray(res.context) ? res.context.join("\n\n") : String(res.context);
  }
  if (sentMessages.length) {
    contexts.push(sentMessages.splice(0).join("\n\n"));
  }
  const out = {};
  if (block) { out.block = true; out.reason = reason || "blocked by extension"; }
  if (input) out.input = input;
  if (contexts.length) out.additionalContext = contexts.join("\n\n");
  if (content !== null) out.content = content;
  if (context !== null) out.context = context;
  return out;
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let chain = Promise.resolve();
rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let parsed;
  try {
    parsed = JSON.parse(trimmed);
  } catch (e) {
    realOut.write(JSON.stringify({ __error: String(e) }) + "\n");
    return;
  }
  if (parsed && parsed.__spavn_ui_response) {
    const pending = pendingUi.get(parsed.__spavn_ui_response.id);
    if (pending) {
      pendingUi.delete(parsed.__spavn_ui_response.id);
      pending(parsed.__spavn_ui_response.value);
    }
    return;
  }
  chain = chain.then(async () => {
    try {
      const out = await handle(parsed);
      realOut.write(JSON.stringify(out) + "\n");
    } catch (e) {
      realOut.write(JSON.stringify({ __error: String((e && e.stack) || e) }) + "\n");
    }
  });
});
"#;

pub fn find_project_root(cwd: &Path) -> PathBuf {
    crate::rules::find_project_root(cwd)
}

fn is_js_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs" | "ts"))
        .unwrap_or(false)
}

fn collect_js(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && is_js_path(p)
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.') || n.ends_with('~'))
                    .unwrap_or(true)
        })
        .collect();
    paths.sort();
    out.extend(paths);
}

fn js_script_paths(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for kind in ["pre", "post", "compacting"] {
        collect_js(&root.join(".spavn/hooks").join(kind), &mut out);
    }
    collect_js(&root.join(".spavn/extensions"), &mut out);
    let user = crate::config::spavn_dir();
    collect_js(&user.join("extensions"), &mut out);
    for kind in ["pre", "post", "compacting"] {
        collect_js(&user.join("hooks").join(kind), &mut out);
    }
    out.sort();
    out.dedup();
    out
}

fn host_path() -> Option<PathBuf> {
    static HOST: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOST.get_or_init(|| {
        let path =
            std::env::temp_dir().join(format!("spavn-ext-worker-{}.mjs", std::process::id()));
        if fs::read_to_string(&path)
            .map(|c| c != WORKER_JS)
            .unwrap_or(true)
        {
            fs::write(&path, WORKER_JS).ok()?;
        }
        Some(path)
    })
    .clone()
}

/// No pipes on purpose: macOS cannot create them close-on-exec atomically, so a worker spawned at
/// the same moment can inherit the write end and `.output()` would then wait for EOF forever.
pub(crate) fn runtime_available(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn runtime() -> Option<&'static str> {
    if runtime_available("bun") {
        Some("bun")
    } else if runtime_available("node") {
        Some("node")
    } else {
        None
    }
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    paths: Vec<PathBuf>,
}

impl Worker {
    fn spawn(root: &Path, paths: &[PathBuf]) -> Result<Self, String> {
        let rt = runtime().ok_or_else(|| "bun/node not found on PATH".to_string())?;
        let host = host_path().ok_or_else(|| "could not write worker host".to_string())?;
        let mut cmd = Command::new(rt);
        cmd.arg(&host);
        for p in paths {
            cmd.arg(p);
        }
        cmd.current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::tools::detach_console(&mut cmd);
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("extension worker spawn failed: {}", e))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "extension worker stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "extension worker stdout unavailable".to_string())?;
        // Extension logs go to stderr; inherited, they would paint over the Full-Screen composer.
        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut raw = Vec::new();
                while matches!(reader.read_until(b'\n', &mut raw), Ok(n) if n > 0) {
                    let text = String::from_utf8_lossy(&raw);
                    let line = text.trim_end_matches(['\r', '\n']);
                    if crate::hud::is_fullscreen_active() {
                        let clean = crate::hud::toolcard::sanitize(line);
                        crate::hud::push_live_stream(&format!("{clean}\n"));
                    } else {
                        eprintln!("{line}");
                    }
                    raw.clear();
                }
            });
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            rx,
            paths: paths.to_vec(),
        })
    }

    fn request(&mut self, payload: &Value) -> Result<Value, String> {
        let line = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        writeln!(self.stdin, "{}", line)
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("extension worker write failed: {}", e))?;
        let deadline = Instant::now() + WORKER_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("extension worker timed out".to_string());
            }
            match self.rx.recv_timeout(remaining) {
                Ok(line) => {
                    let value: Value = serde_json::from_str(&line)
                        .map_err(|e| format!("extension worker bad JSON: {}", e))?;
                    if let Some(err) = value.get("__error").and_then(Value::as_str) {
                        return Err(err.to_string());
                    }
                    if let Some(req) = value.get("__spavn_ui_request") {
                        let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                        let answer = answer_ui_request(req);
                        let response = serde_json::json!({
                            "__spavn_ui_response": { "id": id, "value": answer }
                        });
                        writeln!(self.stdin, "{}", response)
                            .and_then(|_| self.stdin.flush())
                            .map_err(|e| format!("extension worker UI response failed: {}", e))?;
                        continue;
                    }
                    return Ok(value);
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err("extension worker timed out".to_string());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("extension worker closed".to_string());
                }
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_confirm_answer(raw: &str) -> bool {
    matches!(
        raw.trim().to_lowercase().as_str(),
        "y" | "yes" | "e" | "evet"
    )
}

fn parse_select_answer(raw: &str, options: &[Value]) -> Value {
    let t = raw.trim();
    if t.is_empty() {
        return Value::Null;
    }
    if let Ok(idx) = t.parse::<usize>() {
        if idx >= 1 && idx <= options.len() {
            return options[idx - 1].clone();
        }
    }
    if let Some(found) = options.iter().find(|o| {
        o.as_str()
            .map(|s| s.eq_ignore_ascii_case(t))
            .unwrap_or(false)
            || o.get("label")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case(t))
                .unwrap_or(false)
    }) {
        return found.clone();
    }
    Value::Null
}

/// Prompts the human for an extension `pi.ui.*` request. Headless/non-TTY callers get the
/// safe defaults (`false` / `null`) so a timeout or closed stdin never blocks a turn.
fn answer_ui_request(req: &Value) -> Value {
    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
    let message = req.get("message").and_then(Value::as_str).unwrap_or("");
    if !crate::hud::stdin_is_tty() {
        return match kind {
            "confirm" => Value::Bool(false),
            _ => Value::Null,
        };
    }
    crate::hud::pause_active_spinner();
    match kind {
        "confirm" => {
            let ok = crate::hud::read_prompt_line(&format!("\n[extension] {message} [y/N]: "))
                .is_some_and(|ans| parse_confirm_answer(&ans));
            crate::hud::set_title_state(crate::hud::TitleState::Working);
            crate::hud::resume_active_spinner();
            Value::Bool(ok)
        }
        "select" => {
            let options = req
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut prompt = format!("\n[extension] {message}\n");
            for (i, opt) in options.iter().enumerate() {
                let label = opt
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| opt.get("label").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| opt.to_string());
                prompt.push_str(&format!("  {}. {}\n", i + 1, label));
            }
            prompt.push_str(&format!("Select [1-{}]: ", options.len()));
            let value = crate::hud::read_prompt_line(&prompt)
                .map(|ans| parse_select_answer(&ans, &options))
                .unwrap_or(Value::Null);
            crate::hud::set_title_state(crate::hud::TitleState::Working);
            crate::hud::resume_active_spinner();
            value
        }
        "input" => {
            let value = crate::hud::read_prompt_line(&format!("\n[extension] {message}: "))
                .map(|ans| Value::String(ans.trim_end_matches(['\r', '\n']).to_string()))
                .unwrap_or(Value::Null);
            crate::hud::set_title_state(crate::hud::TitleState::Working);
            crate::hud::resume_active_spinner();
            value
        }
        _ => Value::Null,
    }
}

static WORKERS: Mutex<Option<HashMap<PathBuf, Worker>>> = Mutex::new(None);
static TOOLS_CACHE: Mutex<Option<HashMap<PathBuf, Vec<Value>>>> = Mutex::new(None);

/// Sends an event to the project's persistent extension worker.
/// `Ok(None)` means the project has no trusted JS/TS extensions.
pub fn request(cwd: &Path, payload: &Value) -> Result<Option<Value>, String> {
    let root = find_project_root(cwd);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return Ok(None);
    }
    let paths = js_script_paths(&root);
    if paths.is_empty() {
        return Ok(None);
    }
    let mut guard = WORKERS
        .lock()
        .map_err(|_| "extension worker lock poisoned".to_string())?;
    let map = guard.get_or_insert_with(HashMap::new);
    let needs_spawn = match map.get_mut(&root) {
        Some(worker) => {
            worker.paths != paths || matches!(worker.child.try_wait(), Ok(Some(_)) | Err(_))
        }
        None => true,
    };
    if needs_spawn {
        map.remove(&root);
        let worker = Worker::spawn(&root, &paths)?;
        map.insert(root.clone(), worker);
    }
    let result = map.get_mut(&root).unwrap().request(payload);
    if let Err(e) = &result {
        let _ = e;
        map.remove(&root);
    }
    result.map(Some)
}

pub fn invalidate_cache() {
    if let Ok(mut guard) = TOOLS_CACHE.lock() {
        *guard = None;
    }
}

/// Drops cached tool schemas and all persistent workers (used by `/reload`).
pub fn reset() {
    invalidate_cache();
    if let Ok(mut guard) = WORKERS.lock() {
        *guard = None;
    }
}

/// Discovers `pi.registerTool` definitions from trusted project extensions.
pub fn extension_tool_definitions(cwd: &Path) -> Vec<Value> {
    let root = find_project_root(cwd);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return Vec::new();
    }
    if let Ok(guard) = TOOLS_CACHE.lock() {
        if let Some(map) = guard.as_ref() {
            if let Some(hit) = map.get(&root) {
                return hit.clone();
            }
        }
    }
    let tools = match request(
        &root,
        &json!({"event": "__introspect__", "cwd": root.to_string_lossy()}),
    ) {
        Ok(Some(value)) => value
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    if let Ok(mut guard) = TOOLS_CACHE.lock() {
        guard
            .get_or_insert_with(HashMap::new)
            .insert(root, tools.clone());
    }
    tools
}

pub fn run_extension_tool(cwd: &Path, tool: &str, args: &Value) -> Option<String> {
    let known = extension_tool_definitions(cwd);
    if !known
        .iter()
        .any(|t| t.get("name").and_then(Value::as_str) == Some(tool))
    {
        return None;
    }
    let root = find_project_root(cwd);
    match request(
        &root,
        &json!({
            "event": "tool_execute",
            "tool": tool,
            "args": args,
            "cwd": root.to_string_lossy(),
            "tool_call_id": format!("ext-{}", tool),
        }),
    ) {
        Ok(Some(value)) => {
            if value.get("unknown_tool").and_then(Value::as_bool) == Some(true) {
                None
            } else {
                Some(
                    value
                        .get("output")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_default(),
                )
            }
        }
        Ok(None) => None,
        Err(e) => Some(format!("[SPAVN EXTENSION TOOL ERROR: {}] {}", tool, e)),
    }
}

pub fn run_extension_command(cwd: &Path, command: &str, args: &str) -> Option<String> {
    let root = find_project_root(cwd);
    match request(
        &root,
        &json!({
            "event": "command_execute",
            "command": command,
            "args": args,
            "cwd": root.to_string_lossy(),
        }),
    ) {
        Ok(Some(value)) => {
            if value.get("unknown_command").and_then(Value::as_bool) == Some(true) {
                None
            } else {
                Some(
                    value
                        .get("output")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_default(),
                )
            }
        }
        _ => None,
    }
}

/// Runs `tool_call` / `tool_result` / `session.compacting` JS/TS handlers.
pub fn run_js_event(cwd: &Path, payload: &Value) -> Result<Option<Value>, String> {
    request(cwd, payload)
}

pub fn has_js_extensions(cwd: &Path) -> bool {
    let root = find_project_root(cwd);
    !js_script_paths(&root).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_project(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-ext-worker-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".spavn/extensions")).unwrap();
        dir
    }

    #[test]
    fn persistent_worker_registers_tool_and_command_and_keeps_handler_events() {
        if runtime().is_none() {
            return;
        }
        let dir = temp_project("tool");
        fs::write(
            dir.join(".spavn/extensions/ext.mjs"),
            r#"
let __count = 0;
export default function(pi) {
  const z = pi.zod;
  pi.registerTool({
    name: "hello_ext",
    description: "greet",
    parameters: z.object({ name: z.string().min(1), mode: z.union([z.literal("a"), z.literal("b")]).optional(), tags: z.record(z.string()) }),
    execute: async (_id, args) => { __count += 1; return { content: [{ type: "text", text: "hello " + args.name + " #" + __count }] }; },
  });
  pi.registerCommand("ping", { description: "ping", handler: async (args) => "pong " + args });
  pi.on("tool_call", (event) => {
    if (event.tool === "write" && String(event.args.path || "").endsWith(".secret")) {
      return { block: true, reason: "ext-says-no" };
    }
    return { additionalContext: "ext-note" };
  });
}
"#,
        )
        .unwrap();
        let tools = extension_tool_definitions(&dir);
        let tool = tools
            .iter()
            .find(|t| t["name"] == "hello_ext")
            .expect("hello_ext registered");
        assert_eq!(tool["parameters"]["properties"]["name"]["type"], "string");
        assert_eq!(tool["parameters"]["properties"]["name"]["minLength"], 1);
        assert_eq!(
            tool["parameters"]["properties"]["mode"]["anyOf"][0]["const"],
            "a"
        );
        assert_eq!(
            tool["parameters"]["properties"]["tags"]["additionalProperties"]["type"],
            "string"
        );
        let required = tool["parameters"]["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "name"));
        assert!(
            !required.iter().any(|v| v == "mode"),
            "optional field must not be required"
        );
        // Same persistent worker handles tool execution, commands and hooks.
        assert_eq!(
            run_extension_tool(&dir, "hello_ext", &json!({"name": "Neo"})).as_deref(),
            Some("hello Neo #1")
        );
        assert_eq!(
            run_extension_command(&dir, "ping", "x").as_deref(),
            Some("pong x")
        );
        let blocked = run_js_event(
            &dir,
            &json!({"event": "tool_call", "tool": "write", "args": {"path": "a.secret"}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(blocked["block"], true);
        assert_eq!(blocked["reason"], "ext-says-no");
        let (tx, rx) = mpsc::channel();
        let d = dir.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::tools::execute_tool(
                &mut crate::tools::ToolContext::new(
                    crate::tools::AccessMode::Sovereign,
                    "local".to_string(),
                    d,
                    crate::spavn_engine::AgentPhase::Code,
                ),
                "hello_ext",
                &json!({"name": "Worker"}).to_string(),
            ));
        });
        let out = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            out.contains("hello Worker #2"),
            "state must persist across calls: {out}"
        );
        assert!(out.contains("ext-note"), "{out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_ui_answer_parsers() {
        assert!(parse_confirm_answer("y"));
        assert!(parse_confirm_answer("Evet"));
        assert!(!parse_confirm_answer("no"));
        assert!(!parse_confirm_answer(""));
        let options = vec![json!("alpha"), json!({"label": "beta"})];
        assert_eq!(parse_select_answer("1", &options), json!("alpha"));
        assert_eq!(
            parse_select_answer("beta", &options),
            json!({"label": "beta"})
        );
        assert_eq!(parse_select_answer("9", &options), serde_json::Value::Null);
    }
}
