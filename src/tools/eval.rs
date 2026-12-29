//! Persistent stateful Python (`py`) and JavaScript (`js`) REPL kernels.
//!
//! Each language keeps one long-lived child process per SPAVN process so variables, imports,
//! and helper definitions survive across tool calls (until `reset: true` or process exit).
//! Communication uses newline-delimited JSON over `stdin` / `stdout` while user `print()` /
//! `console.log()` output is captured in-memory so the wire protocol never corrupts.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::Duration;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 300;
const MAX_OUTPUT_CHARS: usize = 16_000;

const PY_KERNEL_DRIVER: &str = r#"
import ast, io, json, re, sys, time, traceback

_real_out = sys.stdout
_real_in = sys.stdin
_host_seq = 0

class ShellError(RuntimeError):
    def __init__(self, message, exit_code=1, output=""):
        super().__init__(message)
        self.exit_code = exit_code
        self.output = output

def _spavn_host_call(tool_name, args=None):
    global _host_seq
    _host_seq += 1
    req_id = _host_seq
    payload = {"__spavn_host_call__": {"id": req_id, "tool": str(tool_name), "args": args or {}}}
    _real_out.write(json.dumps(payload, ensure_ascii=False) + "\n")
    _real_out.flush()
    while True:
        line = _real_in.readline()
        if not line:
            raise RuntimeError("SPAVN host bridge closed")
        msg = json.loads(line)
        resp = msg.get("__spavn_host_resp__")
        if resp and resp.get("id") == req_id:
            if not resp.get("ok", True):
                raise RuntimeError(resp.get("error") or "host tool failed")
            return resp.get("result", "")

def _is_shell_failure(out):
    if not out:
        return None
    if out.startswith(("BLOCKED by SPAVN", "User rejected", "User declined", "Sandbox error:", "[SPAVN] READ-ONLY PHASE", "[SPAVN Bash Interceptor]")):
        return 1
    m = re.search(r"\(exit code (-?\d+)\)\s*$", out.strip())
    if m:
        code = int(m.group(1))
        if code != 0:
            return code
    if "[SPAVN Timeout:" in out:
        return -1
    return None

def _prelude_read(path, start_line=None, end_line=None, q=None):
    args = {"path": str(path)}
    if start_line is not None:
        args["start_line"] = int(start_line)
    if end_line is not None:
        args["end_line"] = int(end_line)
    if q is not None:
        args["q"] = str(q)
    return _spavn_host_call("read", args)

def _prelude_write(path, content):
    return _spavn_host_call("write", {"path": str(path), "content": str(content)})

def _prelude_edit(path, old_text=None, new_text="", start_line=None, end_line=None, edits=None):
    args = {"path": str(path)}
    if edits is not None:
        args["edits"] = edits
    else:
        if old_text is not None:
            args["old_text"] = old_text
        args["new_text"] = new_text
        if start_line is not None:
            args["start_line"] = int(start_line)
        if end_line is not None:
            args["end_line"] = int(end_line)
    return _spavn_host_call("edit", args)

def _prelude_sh(command, timeout_sec=None, cwd=None):
    args = {"command": str(command)}
    if timeout_sec is not None:
        args["timeout_sec"] = int(timeout_sec)
    if cwd is not None:
        args["cwd"] = str(cwd)
    out = _spavn_host_call("bash", args)
    code = _is_shell_failure(out)
    if code is not None:
        raise ShellError(out, exit_code=code, output=out)
    return out

def _prelude_search(pattern, path=None, glob=None, case=None, context=None):
    args = {"pattern": str(pattern)}
    if path is not None:
        args["path"] = str(path)
    if glob is not None:
        args["glob"] = str(glob)
    if case is not None:
        args["case"] = bool(case)
    if context is not None:
        args["context"] = int(context)
    return _spavn_host_call("search", args)

def _prelude_glob(pattern, path=None, limit=None, hidden=None):
    args = {"pattern": str(pattern)}
    if path is not None:
        args["path"] = str(path)
    if limit is not None:
        args["limit"] = int(limit)
    if hidden is not None:
        args["hidden"] = bool(hidden)
    return _spavn_host_call("glob", args)

def _prelude_find(query, path=None, keywords=None, limit=None):
    args = {"query": str(query)}
    if path is not None:
        args["path"] = str(path)
    if keywords is not None:
        args["keywords"] = list(keywords)
    if limit is not None:
        args["limit"] = int(limit)
    return _spavn_host_call("find", args)

def _prelude_memory(op="recall", query="", kind=None):
    args = {"op": str(op), "query": str(query)}
    if kind is not None:
        args["kind"] = str(kind)
    return _spavn_host_call("memory", args)

def _prelude_browser(op="open", url=None, **kwargs):
    args = {"op": str(op), **kwargs}
    if url is not None:
        args["url"] = str(url)
    return _spavn_host_call("browser", args)

def _prelude_computer(op="screenshot", **kwargs):
    args = {"op": str(op), **kwargs}
    return _spavn_host_call("computer", args)

class _ToolProxy:
    def __call__(self, name, args=None, **kwargs):
        merged = dict(args or {})
        merged.update(kwargs)
        return _spavn_host_call(name, merged)
    def __getattr__(self, name):
        def _fn(args=None, **kwargs):
            merged = dict(args or {})
            merged.update(kwargs)
            return _spavn_host_call(name, merged)
        return _fn

def _preprocess_magics(src):
    lines = src.splitlines()
    out = []
    timed = False
    for ln in lines:
        s = ln.lstrip()
        indent = ln[:len(ln) - len(s)]
        if s.startswith("!") and len(s) > 1:
            cmd = s[1:].strip()
            out.append(f"{indent}print(sh({cmd!r}), end='' if str(sh({cmd!r})).endswith('\\n') else '\\n')") if False else out.append(f"{indent}sh({cmd!r})")
        elif s.startswith("%time "):
            timed = True
            out.append(indent + s[6:])
        else:
            out.append(ln)
    return "\n".join(out), timed

_ns = {
    "__name__": "__main__",
    "ShellError": ShellError,
    "read": _prelude_read,
    "write": _prelude_write,
    "edit": _prelude_edit,
    "sh": _prelude_sh,
    "search": _prelude_search,
    "glob": _prelude_glob,
    "find": _prelude_find,
    "memory": _prelude_memory,
    "browser": _prelude_browser,
    "computer": _prelude_computer,
    "tool": _ToolProxy(),
}

for _raw in _real_in:
    _raw = _raw.strip()
    if not _raw:
        continue
    try:
        _req = json.loads(_raw)
        _code_raw = _req.get("code", "")
        _code, _timed = _preprocess_magics(_code_raw)
        _buf_out = io.StringIO()
        _buf_err = io.StringIO()
        _res_repr = None
        _err = None
        _ok = True
        sys.stdout = _buf_out
        sys.stderr = _buf_err
        _t0 = time.monotonic() if _timed else None
        try:
            _tree = ast.parse(_code, filename="<eval>", mode="exec")
            if _tree.body and isinstance(_tree.body[-1], ast.Expr):
                _last = _tree.body.pop()
                if _tree.body:
                    exec(compile(_tree, "<eval>", "exec"), _ns)
                _val = eval(compile(ast.Expression(_last.value), "<eval>", "eval"), _ns)
                if _val is not None:
                    _res_repr = repr(_val)
            else:
                exec(compile(_tree, "<eval>", "exec"), _ns)
        except Exception:
            _ok = False
            _err = traceback.format_exc()
        finally:
            if _timed and _t0 is not None:
                _buf_out.write(f"\n[time: {time.monotonic() - _t0:.3f}s]\n")
            sys.stdout = _real_out
            sys.stderr = sys.__stderr__
        _resp = {
            "ok": _ok,
            "stdout": _buf_out.getvalue(),
            "stderr": _buf_err.getvalue(),
            "result": _res_repr,
            "error": _err,
        }
    except Exception as _e:
        _resp = {"ok": False, "stdout": "", "stderr": "", "result": None, "error": str(_e)}
    _real_out.write(json.dumps(_resp, ensure_ascii=False) + "\n")
    _real_out.flush()
"#;

const JS_KERNEL_DRIVER: &str = r#"
const vm = require("node:vm");
const readline = require("node:readline");
const util = require("node:util");

const realOut = process.stdout;
let curOut = [];
let curErr = [];
let hostSeq = 0;
const pendingHost = new Map();

const fmtArgs = (args) =>
  args.map((a) => (typeof a === "string" ? a : util.inspect(a, { depth: 4, colors: false }))).join(" ");

function spavnHostCall(toolName, args = {}) {
  const id = ++hostSeq;
  return new Promise((resolve, reject) => {
    pendingHost.set(id, { resolve, reject });
    realOut.write(JSON.stringify({ __spavn_host_call__: { id, tool: String(toolName), args: args || {} } }) + "\n");
  });
}

function isShellFailure(out) {
  if (!out) return null;
  if (
    out.startsWith("BLOCKED by SPAVN") ||
    out.startsWith("User rejected") ||
    out.startsWith("User declined") ||
    out.startsWith("Sandbox error:") ||
    out.startsWith("[SPAVN] READ-ONLY PHASE") ||
    out.startsWith("[SPAVN Bash Interceptor]")
  ) return 1;
  const m = out.trim().match(/\(exit code (-?\d+)\)$/);
  if (m && Number(m[1]) !== 0) return Number(m[1]);
  if (out.includes("[SPAVN Timeout:")) return -1;
  return null;
}

class ShellError extends Error {
  constructor(message, exitCode = 1, output = "") {
    super(message);
    this.name = "ShellError";
    this.exitCode = exitCode;
    this.output = output;
  }
}

const toolProxy = new Proxy(
  (name, args = {}) => spavnHostCall(name, args),
  {
    get: (_t, prop) => (args = {}) => spavnHostCall(String(prop), args),
  }
);

const sandbox = {
  console: {
    log: (...a) => curOut.push(fmtArgs(a)),
    info: (...a) => curOut.push(fmtArgs(a)),
    warn: (...a) => curErr.push(fmtArgs(a)),
    error: (...a) => curErr.push(fmtArgs(a)),
  },
  ShellError,
  read: (path, opts = {}) => spavnHostCall("read", { path: String(path), ...(opts || {}) }),
  write: (path, content) => spavnHostCall("write", { path: String(path), content: String(content) }),
  edit: (path, oldText, newText, opts = {}) =>
    spavnHostCall("edit", { path: String(path), old_text: oldText, new_text: newText, ...(opts || {}) }),
  sh: async (command, opts = {}) => {
    const out = await spavnHostCall("bash", { command: String(command), ...(opts || {}) });
    const code = isShellFailure(out);
    if (code !== null) throw new ShellError(out, code, out);
    return out;
  },
  search: (pattern, opts = {}) => spavnHostCall("search", { pattern: String(pattern), ...(opts || {}) }),
  glob: (pattern, opts = {}) => spavnHostCall("glob", { pattern: String(pattern), ...(opts || {}) }),
  find: (query, opts = {}) => spavnHostCall("find", { query: String(query), ...(opts || {}) }),
  memory: (op = "recall", query = "", kind = undefined) =>
    spavnHostCall("memory", kind ? { op, query, kind } : { op, query }),
  browser: (opts = {}) => spavnHostCall("browser", opts || {}),
  computer: (opts = {}) => spavnHostCall("computer", opts || {}),
  tool: toolProxy,
  require,
  process,
  Buffer,
  URL,
  URLSearchParams,
  fetch: typeof fetch !== "undefined" ? fetch : undefined,
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
};
sandbox.globalThis = sandbox;
const ctx = vm.createContext(sandbox);

async function runCell(code) {
  try {
    return await vm.runInContext(code, ctx, { filename: "<eval>" });
  } catch (e) {
    const msg = String((e && e.message) || e || "");
    const name = String((e && e.name) || "");
    if (
      (name === "SyntaxError" || e instanceof SyntaxError) &&
      (msg.includes("await is only valid") || msg.includes("Illegal return statement"))
    ) {
      return await vm.runInContext(`(async () => {\n${code}\n})()`, ctx, { filename: "<eval>" });
    }
    throw e;
  }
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
    realOut.write(JSON.stringify({ ok: false, stdout: "", stderr: "", result: null, error: String(e) }) + "\n");
    return;
  }
  if (parsed && parsed.__spavn_host_resp__) {
    const r = parsed.__spavn_host_resp__;
    const p = pendingHost.get(r.id);
    if (p) {
      pendingHost.delete(r.id);
      if (r.ok === false) p.reject(new Error(r.error || "host tool failed"));
      else p.resolve(r.result ?? "");
    }
    return;
  }
  chain = chain.then(async () => {
    curOut = [];
    curErr = [];
    let ok = true;
    let result = null;
    let error = null;
    try {
      const code = String(parsed.code || "");
      const val = await runCell(code);
      if (val !== undefined) {
        result = typeof val === "string" ? val : util.inspect(val, { depth: 4, colors: false });
      }
    } catch (e) {
      ok = false;
      error = (e && e.stack) ? String(e.stack) : String(e);
    }
    realOut.write(JSON.stringify({
      ok,
      stdout: curOut.join("\n"),
      stderr: curErr.join("\n"),
      result,
      error,
    }) + "\n");
  });
});
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvalLang {
    Py,
    Js,
}

impl EvalLang {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "py" | "python" | "python3" => Some(Self::Py),
            "js" | "javascript" | "node" | "bun" => Some(Self::Js),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Py => "py",
            Self::Js => "js",
        }
    }
}

struct KernelProcess {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Option<String>>,
    cwd: PathBuf,
    sandbox: bool,
}

impl KernelProcess {
    fn spawn(
        lang: EvalLang,
        sandbox_root: &Path,
        work_dir: &Path,
        sandbox: bool,
    ) -> Result<Self, String> {
        let mut cmd = match lang {
            EvalLang::Py => {
                let mut c = if sandbox {
                    let mut c = super::shell::sandboxed_command(
                        sandbox_root,
                        crate::config::python_bin(),
                        &["-u", "-c", PY_KERNEL_DRIVER],
                    )?;
                    super::shell::apply_sandbox_env(&mut c);
                    c
                } else {
                    let mut c = Command::new(crate::config::python_bin());
                    c.args(["-u", "-c", PY_KERNEL_DRIVER]);
                    c
                };
                c.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
                c
            }
            EvalLang::Js => {
                let runtime = if Command::new("node")
                    .arg("--version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
                {
                    "node"
                } else {
                    "bun"
                };
                if sandbox {
                    let mut c = super::shell::sandboxed_command(
                        sandbox_root,
                        runtime,
                        &["-e", JS_KERNEL_DRIVER],
                    )?;
                    super::shell::apply_sandbox_env(&mut c);
                    c
                } else {
                    let mut c = Command::new(runtime);
                    c.args(["-e", JS_KERNEL_DRIVER]);
                    c
                }
            }
        };
        cmd.current_dir(work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start {} kernel: {}", lang.label(), e))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to attach kernel stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to attach kernel stdout".to_string())?;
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
        Ok(Self {
            child,
            stdin,
            rx,
            cwd: work_dir.to_path_buf(),
            sandbox,
        })
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

static PY_KERNEL: Mutex<Option<KernelProcess>> = Mutex::new(None);
static JS_KERNEL: Mutex<Option<KernelProcess>> = Mutex::new(None);

fn kernel_slot(lang: EvalLang) -> &'static Mutex<Option<KernelProcess>> {
    match lang {
        EvalLang::Py => &PY_KERNEL,
        EvalLang::Js => &JS_KERNEL,
    }
}

/// Terminates any persistent Python/JS eval kernels cleanly on process exit.
pub fn shutdown_kernels() {
    for slot in [&PY_KERNEL, &JS_KERNEL] {
        if let Ok(mut guard) = slot.lock() {
            if let Some(k) = guard.take() {
                k.kill();
            }
        }
    }
}

fn clip_output(s: &str) -> String {
    if s.chars().count() <= MAX_OUTPUT_CHARS {
        s.to_string()
    } else {
        let head: String = s.chars().take(MAX_OUTPUT_CHARS).collect();
        format!(
            "{}\n[...truncated {} chars]",
            head,
            s.chars().count() - MAX_OUTPUT_CHARS
        )
    }
}

pub(crate) fn exec_eval(ctx: &mut ToolContext, args: &Value) -> String {
    let raw_lang = get_str_alias(args, &["language", "lang"]);
    let lang = match EvalLang::parse(raw_lang) {
        Some(l) => l,
        None => {
            return format!(
                "Eval error: unsupported language '{}'. Use 'py' or 'js'.",
                raw_lang
            );
        }
    };
    let code = get_str_alias(args, &["code", "script", "source"]);
    let reset = args.get("reset").and_then(|v| v.as_bool()).unwrap_or(false);
    let timeout_secs = args
        .get("timeout_sec")
        .or_else(|| args.get("timeout"))
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);

    if ctx.access == AccessMode::Safe
        && !code.trim().is_empty()
        && !prompt_user_approval(
            ctx,
            &format!("Persistent Eval ({})", lang.label()),
            &code.chars().take(300).collect::<String>(),
        )
    {
        return "User rejected eval in SAFE mode.".to_string();
    }

    let slot = kernel_slot(lang);
    let mut guard = match slot.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    let mut notice = String::new();
    if reset {
        if let Some(old) = guard.take() {
            old.kill();
        }
        if code.trim().is_empty() {
            return format!("[eval:{}] Kernel reset.", lang.label());
        }
        notice.push_str("[kernel reset] ");
    }

    if code.trim().is_empty() {
        return "Eval error: missing 'code' parameter (or pass `reset: true`).".to_string();
    }

    let target_cwd = ctx.last_cwd.clone();
    let needs_spawn = if let Some(k) = guard.as_mut() {
        if k.is_alive() && k.cwd == target_cwd && k.sandbox == ctx.sandbox {
            false
        } else {
            if let Some(old) = guard.take() {
                old.kill();
            }
            if !reset {
                notice.push_str("[kernel restarted] ");
            }
            true
        }
    } else {
        true
    };
    let sandbox_root = ctx.effective_workspace_cwd();
    if needs_spawn {
        match KernelProcess::spawn(lang, &sandbox_root, &target_cwd, ctx.sandbox) {
            Ok(k) => *guard = Some(k),
            Err(e) => return format!("Eval error: {}", e),
        }
    }

    let payload = format!("{}\n", json!({ "code": code }));
    let write_res = {
        let Some(k) = guard.as_mut() else {
            return format!("Eval error: {} kernel unavailable", lang.label());
        };
        k.stdin
            .write_all(payload.as_bytes())
            .and_then(|_| k.stdin.flush())
    };
    if let Err(e) = write_res {
        if let Some(old) = guard.take() {
            old.kill();
        }
        return format!(
            "Eval error: failed writing to {} kernel: {}",
            lang.label(),
            e
        );
    }

    loop {
        let recv = {
            let Some(k) = guard.as_ref() else {
                return format!("Eval error: {} kernel unavailable", lang.label());
            };
            k.rx.recv_timeout(Duration::from_secs(timeout_secs))
        };

        return match recv {
            Ok(Some(line)) => {
                let parsed: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(e) => {
                        return format!("Eval protocol error: {} (raw: {})", e, clip_output(&line))
                    }
                };
                if let Some(call) = parsed.get("__spavn_host_call__") {
                    let id = call.get("id").and_then(Value::as_u64).unwrap_or(0);
                    let tool_name = call.get("tool").and_then(Value::as_str).unwrap_or("");
                    let tool_args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    let norm = tool_name.trim().to_ascii_lowercase();
                    let resp_payload =
                        if matches!(norm.as_str(), "eval" | "repl" | "python" | "notebook") {
                            json!({
                                "__spavn_host_resp__": {
                                    "id": id,
                                    "ok": false,
                                    "error": "recursive eval() call is not allowed"
                                }
                            })
                        } else {
                            let out = if matches!(
                                norm.as_str(),
                                "read" | "read_file" | "cat" | "view" | "notebookread"
                            ) {
                                let mut eval_read_ctx = ctx.clone();
                                eval_read_ctx.read_ranges.clear();
                                let res = crate::tools::execute_tool(
                                    &mut eval_read_ctx,
                                    tool_name,
                                    &tool_args.to_string(),
                                );
                                ctx.read_mtimes.extend(eval_read_ctx.read_mtimes);
                                ctx.read_hashes.extend(eval_read_ctx.read_hashes);
                                res
                            } else {
                                crate::tools::execute_tool(ctx, tool_name, &tool_args.to_string())
                            };
                            json!({
                                "__spavn_host_resp__": {
                                    "id": id,
                                    "ok": true,
                                    "result": out
                                }
                            })
                        };
                    let wire = format!("{resp_payload}\n");
                    let wres = {
                        let Some(k) = guard.as_mut() else {
                            return format!("Eval error: {} kernel unavailable", lang.label());
                        };
                        k.stdin
                            .write_all(wire.as_bytes())
                            .and_then(|_| k.stdin.flush())
                    };
                    if let Err(e) = wres {
                        if let Some(old) = guard.take() {
                            old.kill();
                        }
                        return format!(
                            "Eval error: failed sending host response to {} kernel: {}",
                            lang.label(),
                            e
                        );
                    }
                    continue;
                }
                let ok = parsed.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                let stdout = parsed.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
                let stderr = parsed.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
                let result = parsed.get("result").and_then(|v| v.as_str());
                let error = parsed.get("error").and_then(|v| v.as_str());

                let mut out = String::new();
                if !notice.is_empty() {
                    out.push_str(&notice);
                    out.push('\n');
                }
                if !stdout.is_empty() {
                    out.push_str(stdout.trim_end_matches('\n'));
                    out.push('\n');
                }
                if !stderr.is_empty() {
                    out.push_str("[stderr]\n");
                    out.push_str(stderr.trim_end_matches('\n'));
                    out.push('\n');
                }
                if let Some(r) = result {
                    if !r.is_empty() {
                        out.push_str("=> ");
                        out.push_str(r);
                        out.push('\n');
                    }
                }
                if !ok {
                    if let Some(err) = error {
                        out.push_str("[error]\n");
                        out.push_str(err.trim_end_matches('\n'));
                        out.push('\n');
                    }
                }
                let trimmed = out.trim();
                if trimmed.is_empty() {
                    format!("[eval:{}] (ok, no output)", lang.label())
                } else {
                    clip_output(trimmed)
                }
            }
            Ok(None) => {
                if let Some(old) = guard.take() {
                    old.kill();
                }
                format!(
                "Eval error: {} kernel exited unexpectedly (state lost; next call starts fresh).",
                lang.label()
            )
            }
            Err(_) => {
                if let Some(old) = guard.take() {
                    old.kill();
                }
                format!(
                "Eval timeout after {}s: {} kernel killed (state lost; next call starts fresh).",
                timeout_secs,
                lang.label()
            )
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spavn_engine::AgentPhase;

    static PY_TEST_SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn python_kernel_persists_state_and_resets() {
        let _serial = PY_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir();
        let mut ctx =
            ToolContext::new(AccessMode::Auto, "local".to_string(), dir, AgentPhase::Code);
        let r1 = exec_eval(
            &mut ctx,
            &json!({ "language": "py", "code": "x_spavn_test = 21\nx_spavn_test * 2", "reset": true }),
        );
        assert!(r1.contains("=> 42"), "r1={r1}");

        let r2 = exec_eval(
            &mut ctx,
            &json!({ "language": "py", "code": "x_spavn_test + 8" }),
        );
        assert!(r2.contains("=> 29"), "r2={r2}");

        let r3 = exec_eval(
            &mut ctx,
            &json!({ "language": "py", "code": "x_spavn_test", "reset": true }),
        );
        assert!(r3.contains("NameError"), "r3={r3}");
    }

    #[test]
    fn js_kernel_persists_state_across_cells() {
        let _guard = PY_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let has_js_runtime = ["node", "bun"].iter().any(|bin| {
            Command::new(bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
        if !has_js_runtime {
            return;
        }
        let dir = std::env::temp_dir();
        let mut ctx =
            ToolContext::new(AccessMode::Auto, "local".to_string(), dir, AgentPhase::Code);
        let r1 = exec_eval(
            &mut ctx,
            &json!({ "language": "js", "code": "var spavnVal = 10; spavnVal * 3", "reset": true }),
        );
        assert!(r1.contains("=> 30"), "r1={r1}");

        let r2 = exec_eval(
            &mut ctx,
            &json!({ "language": "js", "code": "console.log('hi'); spavnVal + 5" }),
        );
        assert!(r2.contains("hi") && r2.contains("=> 15"), "r2={r2}");
    }

    #[test]
    fn sandboxed_py_kernel_scrubs_secret_env_vars_and_shutdown_cleans_up() {
        let _serial = PY_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let can_sandbox = (cfg!(target_os = "macos")
            && Path::new("/usr/bin/sandbox-exec").exists())
            || (cfg!(target_os = "linux")
                && (Path::new("/usr/bin/bwrap").exists() || Path::new("/bin/bwrap").exists()));
        if !can_sandbox {
            return;
        }
        let prev = std::env::var("OPENAI_API_KEY").ok();
        // Crate-wide env lock: the sandbox scrubs every secret-looking variable, so this test must
        // not overlap another test that reads or writes the environment.
        let _env = crate::test_support::lock_env();
        std::env::set_var("OPENAI_API_KEY", "sk-spavn-test-secret-should-be-scrubbed");
        let dir = std::env::temp_dir();
        let mut ctx =
            ToolContext::new(AccessMode::Auto, "local".to_string(), dir, AgentPhase::Code);
        ctx.sandbox = true;
        let out = exec_eval(
            &mut ctx,
            &json!({
                "language": "py",
                "code": "import os; os.environ.get('OPENAI_API_KEY', 'SCRUBBED')",
                "reset": true
            }),
        );
        shutdown_kernels();
        match prev {
            Some(v) => std::env::set_var("OPENAI_API_KEY", v),
            None => std::env::remove_var("OPENAI_API_KEY"),
        }
        assert!(
            out.contains("SCRUBBED") && !out.contains("sk-spavn-test-secret"),
            "sandboxed eval leaked OPENAI_API_KEY: {out}"
        );
        assert!(PY_KERNEL.lock().unwrap().is_none());
    }

    #[test]
    fn eval_host_bridge_exposes_read_write_sh_and_tool_proxy_in_py_and_js() {
        let _serial = PY_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let ws = std::env::temp_dir().join(format!("spavn-eval-bridge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&ws);
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("sample.txt"), "alpha\nbeta\ngamma\n").unwrap();

        let mut ctx = ToolContext::new(
            AccessMode::Sovereign,
            "local".to_string(),
            ws.clone(),
            AgentPhase::Code,
        );
        let py_out = exec_eval(
            &mut ctx,
            &json!({
                "language": "py",
                "reset": true,
                "code": "txt = read('sample.txt')\ng = glob('*.txt')\ns = sh('echo ok_bridge')\n( 'beta' in txt, 'sample.txt' in g, 'ok_bridge' in s )"
            }),
        );
        assert!(
            py_out.contains("(True, True, True)"),
            "expected py bridge tuple, got: {py_out}"
        );

        let has_js = ["node", "bun"].iter().any(|bin| {
            Command::new(bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
        if has_js {
            let js_out = exec_eval(
                &mut ctx,
                &json!({
                    "language": "js",
                    "reset": true,
                    "code": "const t = await read('sample.txt'); const f = await tool.glob({ pattern: '*.txt' }); return t.includes('gamma') && f.includes('sample.txt');"
                }),
            );
            assert!(
                js_out.contains("=> true"),
                "expected js async bridge true, got: {js_out}"
            );
        }

        shutdown_kernels();
        let _ = fs::remove_dir_all(&ws);
    }
}
