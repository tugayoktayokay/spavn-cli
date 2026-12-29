//! Minimal Debug Adapter Protocol (DAP) client (port of OMP's DAP surface).
//!
//! Speaks DAP's `Content-Length` JSON framing to stdio debug adapters configured
//! in `~/.spavn/dap.json` or `<project>/.spavn/dap.json`:
//!
//! ```json
//! { "adapters": { "debugpy": { "command": "python3", "args": ["-m", "debugpy.adapter"] } } }
//! ```
//!
//! Supported ops: `launch`, `attach`, `status`, `disconnect`,
//! `set_breakpoints`, `continue`, `next`, `step_in`, `step_out`, `pause`,
//! `threads`, `stack_trace`, `scopes`, `variables`, `evaluate`.

use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DAP_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
struct AdapterConfig {
    command: String,
    args: Vec<String>,
    connect_mode: String,
    host: Option<String>,
    port: Option<u16>,
    #[cfg_attr(not(unix), allow(dead_code))]
    socket: Option<String>,
}

fn read_adapter_configs(path: &Path) -> HashMap<String, AdapterConfig> {
    let mut out = HashMap::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    let map = val
        .get("adapters")
        .and_then(Value::as_object)
        .or_else(|| val.as_object());
    let Some(map) = map else {
        return out;
    };
    for (name, cfg) in map {
        let Some(command) = cfg.get("command").and_then(Value::as_str) else {
            continue;
        };
        if command.trim().is_empty() {
            continue;
        }
        let args = cfg
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let connect_mode = cfg
            .get("connectMode")
            .or_else(|| cfg.get("connect_mode"))
            .and_then(Value::as_str)
            .unwrap_or("stdio")
            .to_ascii_lowercase();
        let host = cfg
            .get("host")
            .or_else(|| cfg.get("connectHost"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let port = cfg.get("port").and_then(Value::as_u64).map(|p| p as u16);
        let socket = cfg
            .get("socket")
            .or_else(|| cfg.get("socketPath"))
            .or_else(|| cfg.get("path"))
            .and_then(Value::as_str)
            .map(str::to_string);
        out.insert(
            name.clone(),
            AdapterConfig {
                command: command.to_string(),
                args,
                connect_mode,
                host,
                port,
                socket,
            },
        );
    }
    out
}

fn resolve_adapter(cwd: &Path, name: &str) -> Option<AdapterConfig> {
    let root = crate::rules::find_project_root(cwd);
    let mut merged = HashMap::new();
    // Builtin defaults (OMP defaults.json subset).
    merged.insert(
        "gdb".to_string(),
        AdapterConfig {
            command: "gdb".to_string(),
            args: vec!["-i".to_string(), "dap".to_string()],
            connect_mode: "stdio".to_string(),
            host: None,
            port: None,
            socket: None,
        },
    );
    merged.insert(
        "lldb-dap".to_string(),
        AdapterConfig {
            command: "lldb-dap".to_string(),
            args: Vec::new(),
            connect_mode: "stdio".to_string(),
            host: None,
            port: None,
            socket: None,
        },
    );
    merged.insert(
        "debugpy".to_string(),
        AdapterConfig {
            command: crate::config::python_bin().to_string(),
            args: vec!["-m".to_string(), "debugpy.adapter".to_string()],
            connect_mode: "stdio".to_string(),
            host: None,
            port: None,
            socket: None,
        },
    );
    merged.insert(
        "dlv".to_string(),
        AdapterConfig {
            command: "dlv".to_string(),
            args: vec!["dap".to_string(), "--listen=127.0.0.1:0".to_string()],
            connect_mode: "socket".to_string(),
            host: None,
            port: None,
            socket: None,
        },
    );
    merged.insert(
        "js-debug-adapter".to_string(),
        AdapterConfig {
            command: "js-debug-adapter".to_string(),
            args: Vec::new(),
            connect_mode: "tcp".to_string(),
            host: None,
            port: None,
            socket: None,
        },
    );
    for path in [
        crate::config::spavn_dir().join("dap.json"),
        root.join(".spavn/dap.json"),
    ] {
        for (k, v) in read_adapter_configs(&path) {
            merged.insert(k, v);
        }
    }
    merged.get(name).cloned()
}

struct DapSession {
    child: Option<Child>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Value>,
    next_seq: i64,
    events: Vec<Value>,
    socket_path: Option<std::path::PathBuf>,
}

fn spawn_reader<R: Read + Send + 'static>(stdout: R) -> Receiver<Value> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut content_length = 0usize;
            let mut saw_header = false;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(_) => return,
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                    if let Ok(n) = rest.trim().parse::<usize>() {
                        content_length = n;
                        saw_header = true;
                    }
                }
            }
            if !saw_header || content_length == 0 {
                continue;
            }
            let mut buf = vec![0u8; content_length];
            if reader.read_exact(&mut buf).is_err() {
                return;
            }
            if let Ok(value) = serde_json::from_slice::<Value>(&buf) {
                if tx.send(value).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

impl DapSession {
    fn spawn(cfg: &AdapterConfig, cwd: &Path) -> Result<Self, String> {
        match cfg.connect_mode.as_str() {
            "unix" | "unix-socket" => Self::spawn_unix(cfg, cwd),
            "socket" | "tcp" => Self::spawn_socket(cfg, cwd),
            _ => Self::spawn_stdio(cfg, cwd),
        }
    }

    #[cfg(unix)]
    fn spawn_unix(cfg: &AdapterConfig, cwd: &Path) -> Result<Self, String> {
        use std::os::unix::net::UnixStream;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let socket_path = cfg
            .socket
            .clone()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join(format!("spavn-dap-{}-{}.sock", std::process::id(), stamp))
                    .to_string_lossy()
                    .to_string()
            });
        let socket_path_buf = std::path::PathBuf::from(&socket_path);
        let _ = fs::remove_file(&socket_path_buf);
        let mut args = cfg.args.clone();
        let mut substituted = false;
        for arg in &mut args {
            if arg.contains("${socket}") {
                *arg = arg.replace("${socket}", &socket_path);
                substituted = true;
            }
        }
        if !substituted {
            if let Some(pos) = args
                .iter()
                .position(|a| a == "--socket" || a == "--listen-unix")
            {
                if pos + 1 < args.len() {
                    args[pos + 1] = socket_path.clone();
                    substituted = true;
                }
            }
        }
        if !substituted {
            args.push("--socket".to_string());
            args.push(socket_path.clone());
        }
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("DAP adapter spawn failed (`{}`): {}", cfg.command, e))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&socket_path) {
                break stream;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = fs::remove_file(&socket_path_buf);
                return Err(format!(
                    "DAP adapter `{}` did not open unix socket `{}` within 5s",
                    cfg.command, socket_path
                ));
            }
            if let Ok(Some(_)) = child.try_wait() {
                let _ = fs::remove_file(&socket_path_buf);
                return Err(format!(
                    "DAP adapter `{}` exited before opening unix socket `{}`",
                    cfg.command, socket_path
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let rx = spawn_reader(reader_stream);
        Ok(Self {
            child: Some(child),
            writer: Box::new(stream),
            rx,
            next_seq: 0,
            events: Vec::new(),
            socket_path: Some(socket_path_buf),
        })
    }

    #[cfg(not(unix))]
    fn spawn_unix(cfg: &AdapterConfig, _cwd: &Path) -> Result<Self, String> {
        Err(format!(
            "DAP adapter `{}` requests connectMode=unix, but unix sockets are not supported on this platform",
            cfg.command
        ))
    }

    fn spawn_stdio(cfg: &AdapterConfig, cwd: &Path) -> Result<Self, String> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("DAP adapter spawn failed (`{}`): {}", cfg.command, e))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "DAP adapter stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "DAP adapter stdout unavailable".to_string())?;
        let rx = spawn_reader(stdout);
        Ok(Self {
            child: Some(child),
            writer: Box::new(stdin),
            rx,
            next_seq: 0,
            events: Vec::new(),
            socket_path: None,
        })
    }

    fn spawn_socket(cfg: &AdapterConfig, cwd: &Path) -> Result<Self, String> {
        let mut args = cfg.args.clone();
        let host = cfg.host.clone().unwrap_or_else(|| "127.0.0.1".to_string());
        if let Some(explicit_port) = cfg.port {
            return Self::spawn_and_connect_port(cfg, cwd, &args, &host, explicit_port);
        }
        if cfg.connect_mode == "tcp" && cfg.port.is_none() {
            // Reserve a free port for adapters that accept `--port`.
            let listener = TcpListener::bind((host.as_str(), 0))
                .map_err(|e| format!("DAP free port allocation failed: {}", e))?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            drop(listener);
            let mut substituted = false;
            for arg in &mut args {
                if arg.contains("${port}") {
                    *arg = arg.replace("${port}", &port.to_string());
                    substituted = true;
                }
            }
            if !substituted {
                if let Some(pos) = args.iter().position(|a| a == "--port" || a == "-p") {
                    if pos + 1 < args.len() {
                        args[pos + 1] = port.to_string();
                        substituted = true;
                    }
                }
            }
            if !substituted {
                args.push("--port".to_string());
                args.push(port.to_string());
            }
            return Self::spawn_and_connect_port(cfg, cwd, &args, &host, port);
        }
        // `socket` mode with adapter-announced port: parse stdout/stderr for HOST:PORT.
        Self::spawn_socket_auto(cfg, cwd, &args, &host)
    }

    fn spawn_and_connect_port(
        cfg: &AdapterConfig,
        cwd: &Path,
        args: &[String],
        host: &str,
        port: u16,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("DAP adapter spawn failed (`{}`): {}", cfg.command, e))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            if let Ok(stream) = TcpStream::connect((host, port)) {
                break stream;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                return Err(format!(
                    "DAP adapter `{}` did not listen on {}:{} within 5s",
                    cfg.command, host, port
                ));
            }
            if let Ok(Some(_)) = child.try_wait() {
                return Err(format!(
                    "DAP adapter `{}` exited before listening on {}:{}",
                    cfg.command, host, port
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Self::from_tcp(child, stream)
    }

    fn spawn_socket_auto(
        cfg: &AdapterConfig,
        cwd: &Path,
        args: &[String],
        default_host: &str,
    ) -> Result<Self, String> {
        use std::io::Read as _;
        let mut cmd = Command::new(&cfg.command);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::tools::drop_inherited_fds(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("DAP adapter spawn failed (`{}`): {}", cfg.command, e))?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let (tx, rx) = mpsc::channel::<String>();
        let pipes: Vec<Option<Box<dyn Read + Send>>> = vec![
            stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
            stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        ];
        for mut p in pipes.into_iter().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                let mut acc = String::new();
                let mut announced = false;
                loop {
                    match p.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if announced {
                                continue;
                            }
                            acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                            if let Some(addr) = find_host_port(&acc) {
                                let _ = tx.send(addr);
                                announced = true;
                                continue;
                            }
                            if acc.len() > 8192 {
                                let start = acc.len() - 4096;
                                acc = acc[start..].to_string();
                            }
                        }
                    }
                }
            });
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        let addr = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = child.kill();
                return Err(format!(
                    "DAP adapter `{}` did not announce a listening address",
                    cfg.command
                ));
            }
            match rx.recv_timeout(remaining) {
                Ok(addr) => break addr,
                Err(_) => {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return Err(format!(
                            "DAP adapter `{}` exited before announcing a port",
                            cfg.command
                        ));
                    }
                }
            }
        };
        let (host, port) = split_host_port(&addr).unwrap_or_else(|| (default_host.to_string(), 0));
        if port == 0 {
            let _ = child.kill();
            return Err(format!("DAP adapter announced invalid address `{}`", addr));
        }
        let stream = TcpStream::connect((host.as_str(), port))
            .map_err(|e| format!("DAP connect {}:{} failed: {}", host, port, e))?;
        Self::from_tcp(child, stream)
    }

    fn from_tcp(child: Child, stream: TcpStream) -> Result<Self, String> {
        let reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let rx = spawn_reader(reader_stream);
        Ok(Self {
            child: Some(child),
            writer: Box::new(stream),
            rx,
            next_seq: 0,
            events: Vec::new(),
            socket_path: None,
        })
    }

    fn send(&mut self, value: &Value) -> Result<(), String> {
        let body = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        write!(self.writer, "Content-Length: {}\r\n\r\n", body.len())
            .map_err(|e| format!("DAP write error: {}", e))?;
        self.writer
            .write_all(&body)
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("DAP write error: {}", e))
    }

    fn request(&mut self, command: &str, arguments: Value) -> Result<Value, String> {
        self.next_seq += 1;
        let seq = self.next_seq;
        self.send(&json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        }))?;
        let deadline = Instant::now() + DAP_REQUEST_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("DAP `{}` timed out", command));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
                    if msg_type == "response"
                        && msg.get("request_seq").and_then(Value::as_i64) == Some(seq)
                    {
                        if msg.get("success").and_then(Value::as_bool) == Some(false) {
                            let detail = msg
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("adapter rejected request");
                            return Err(format!("DAP `{}` failed: {}", command, detail));
                        }
                        return Ok(msg.get("body").cloned().unwrap_or(Value::Null));
                    }
                    if msg_type == "event" {
                        self.events.push(msg);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("DAP `{}` timed out", command));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("DAP adapter closed the connection".to_string());
                }
            }
        }
    }

    fn take_event(&mut self, event: &str) -> Option<Value> {
        if let Some(pos) = self
            .events
            .iter()
            .position(|e| e.get("event").and_then(Value::as_str) == Some(event))
        {
            return Some(self.events.remove(pos));
        }
        None
    }

    fn wait_event(&mut self, event: &str, max_wait: Duration) -> Option<Value> {
        if let Some(ev) = self.take_event(event) {
            return Some(ev);
        }
        let deadline = Instant::now() + max_wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if msg.get("type").and_then(Value::as_str) == Some("event") {
                        if msg.get("event").and_then(Value::as_str) == Some(event) {
                            return Some(msg);
                        }
                        self.events.push(msg);
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for DapSession {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = &self.socket_path {
            let _ = fs::remove_file(path);
        }
    }
}

static SESSION: Mutex<Option<DapSession>> = Mutex::new(None);

fn session_alive(session: &mut DapSession) -> bool {
    match session.child.as_mut() {
        Some(child) => matches!(child.try_wait(), Ok(None)),
        None => true,
    }
}

fn find_host_port(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if !(lower.contains("listen") || lower.contains("address")) {
        return None;
    }
    for token in text.split_whitespace() {
        let clean = token.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && c != '.' && c != ':' && c != '[' && c != ']'
        });
        if clean.contains(':') && clean.matches(':').count() == 1 {
            if let Some((h, p)) = clean.rsplit_once(':') {
                let h = h.trim_matches(['[', ']']);
                if !h.chars().all(|c| c.is_ascii_digit() || c == '.') && h != "localhost" {
                    continue;
                }
                if p.parse::<u16>().is_ok() {
                    return Some(format!("{}:{}", h, p));
                }
            }
        }
    }
    None
}

fn split_host_port(addr: &str) -> Option<(String, u16)> {
    let (h, p) = addr.rsplit_once(':')?;
    Some((h.to_string(), p.parse::<u16>().ok()?))
}

fn compact_json(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    if text.len() > 1600 {
        format!("{}…", text.chars().take(1600).collect::<String>())
    } else {
        text
    }
}

fn format_threads(body: &Value) -> String {
    let Some(threads) = body.get("threads").and_then(Value::as_array) else {
        return compact_json(body);
    };
    if threads.is_empty() {
        return "(no threads)".to_string();
    }
    threads
        .iter()
        .map(|t| {
            format!(
                "- thread {}: {}",
                t.get("id").and_then(Value::as_i64).unwrap_or(0),
                t.get("name").and_then(Value::as_str).unwrap_or("?")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_stack_trace(body: &Value) -> String {
    let Some(frames) = body.get("stackFrames").and_then(Value::as_array) else {
        return compact_json(body);
    };
    frames
        .iter()
        .map(|f| {
            format!(
                "- frame {}: {} at {}:{}:{}",
                f.get("id").and_then(Value::as_i64).unwrap_or(0),
                f.get("name").and_then(Value::as_str).unwrap_or("?"),
                f.get("source")
                    .and_then(|s| s.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                f.get("line").and_then(Value::as_i64).unwrap_or(0),
                f.get("column").and_then(Value::as_i64).unwrap_or(0)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_named_list(body: &Value, key: &str, label_key: &str, id_key: &str) -> String {
    let Some(items) = body.get(key).and_then(Value::as_array) else {
        return compact_json(body);
    };
    if items.is_empty() {
        return format!("(no {})", key);
    }
    items
        .iter()
        .map(|item| {
            format!(
                "- {} ({}): {}",
                item.get(label_key)
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                item.get(id_key).and_then(Value::as_i64).unwrap_or(0),
                item.get("value").and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn start_session(cwd: &Path, args: &Value, mode: &str) -> String {
    let adapter_name = get_str_alias(args, &["adapter"]);
    let adapter_name = if adapter_name.trim().is_empty() {
        "lldb-dap"
    } else {
        adapter_name.trim()
    };
    let Some(cfg) = resolve_adapter(cwd, adapter_name) else {
        return format!(
            "DAP error: unknown adapter `{}`. Configure it in ~/.spavn/dap.json or .spavn/dap.json.",
            adapter_name
        );
    };
    // Stop any previous session.
    if let Ok(mut guard) = SESSION.lock() {
        if let Some(mut old) = guard.take() {
            let _ = old.request("disconnect", json!({"terminateDebuggee": true}));
        }
    }
    let mut session = match DapSession::spawn(&cfg, cwd) {
        Ok(s) => s,
        Err(e) => return format!("DAP error: {}", e),
    };
    let init_args = json!({
        "clientID": "spavn",
        "clientName": "spavn",
        "adapterID": adapter_name,
        "locale": "en-US",
        "linesStartAt1": true,
        "columnsStartAt1": true,
        "pathFormat": "path",
        "supportsRunInTerminalRequest": false,
        "supportsVariableType": true,
    });
    if let Err(e) = session.request("initialize", init_args) {
        return format!("DAP error: {}", e);
    }
    // Wait briefly for `initialized` event; adapters that don't emit it still work.
    let _ = session.wait_event("initialized", Duration::from_millis(500));
    let mut req = args
        .get("arguments")
        .cloned()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = req.as_object_mut() {
        obj.insert("request".to_string(), json!(mode));
        if let Some(program) = args.get("program").and_then(Value::as_str) {
            obj.insert("program".to_string(), json!(program));
        }
        if let Some(cwd_arg) = args.get("cwd").and_then(Value::as_str) {
            obj.insert("cwd".to_string(), json!(cwd_arg));
        }
        if let Some(stop) = args.get("stop_on_entry").and_then(Value::as_bool) {
            obj.insert("stopOnEntry".to_string(), json!(stop));
        }
        if let Some(program_args) = args.get("program_args").and_then(Value::as_array) {
            obj.insert("args".to_string(), json!(program_args));
        }
    }
    if let Err(e) = session.request(mode, req) {
        return format!("DAP error: {}", e);
    }
    let _ = session.request("configurationDone", json!({}));
    if let Ok(mut guard) = SESSION.lock() {
        *guard = Some(session);
    }
    format!("DAP {} started (adapter={}).", mode, adapter_name)
}

pub(crate) fn exec_dap(ctx: &mut ToolContext, args: &Value) -> String {
    let cwd = ctx.effective_workspace_cwd();
    let root = crate::rules::find_project_root(&cwd);
    if !crate::rules::is_project_trusted_for_execution(&root) {
        return "DAP error: project is not trusted to execute debug adapters (see ~/.spavn/trusted-projects).".to_string();
    }
    let op = get_str_alias(args, &["op", "operation"])
        .trim()
        .to_ascii_lowercase();
    let op = if op.is_empty() {
        "status".to_string()
    } else {
        op
    };
    match op.as_str() {
        "launch" => return start_session(&cwd, args, "launch"),
        "attach" => return start_session(&cwd, args, "attach"),
        "status" => {
            let mut guard = match SESSION.lock() {
                Ok(g) => g,
                Err(_) => return "DAP error: session lock poisoned".to_string(),
            };
            let Some(session) = guard.as_mut() else {
                return "(no active DAP session)".to_string();
            };
            return if session_alive(session) {
                format!(
                    "DAP session active ({} buffered event(s)).",
                    session.events.len()
                )
            } else {
                *guard = None;
                "(no active DAP session)".to_string()
            };
        }
        "disconnect" => {
            let mut guard = match SESSION.lock() {
                Ok(g) => g,
                Err(_) => return "DAP error: session lock poisoned".to_string(),
            };
            let Some(mut session) = guard.take() else {
                return "(no active DAP session)".to_string();
            };
            let out = session.request("disconnect", json!({"terminateDebuggee": true}));
            return match out {
                Ok(_) => "DAP disconnected.".to_string(),
                Err(e) => format!("DAP disconnected (with warning: {}).", e),
            };
        }
        _ => {}
    }
    let mut guard = match SESSION.lock() {
        Ok(g) => g,
        Err(_) => return "DAP error: session lock poisoned".to_string(),
    };
    let Some(session) = guard.as_mut() else {
        return "DAP error: no active session; call op='launch' or op='attach' first.".to_string();
    };
    if !session_alive(session) {
        *guard = None;
        return "DAP error: adapter process exited; start a new session.".to_string();
    }
    let thread_id = args.get("thread_id").and_then(Value::as_i64).unwrap_or(1);
    let result = match op.as_str() {
        "set_breakpoints" => {
            let path = get_str_alias(args, &["path", "file"]);
            let resolved = if path.is_empty() {
                String::new()
            } else {
                expand_tilde(path).to_string_lossy().to_string()
            };
            let lines: Vec<Value> = args
                .get("lines")
                .and_then(Value::as_array)
                .map(|a| a.to_vec())
                .or_else(|| {
                    args.get("line").and_then(Value::as_i64).map(|l| vec![json!(l)])
                })
                .unwrap_or_default();
            let bps: Vec<Value> = lines.iter().map(|l| json!({"line": l})).collect();
            session.request(
                "setBreakpoints",
                json!({"source": {"path": resolved}, "breakpoints": bps}),
            )
            .map(|body| {
                let list = body
                    .get("breakpoints")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let verified = list
                    .iter()
                    .filter(|b| b.get("verified").and_then(Value::as_bool) == Some(true))
                    .count();
                format!("Set {} breakpoint(s) on {} ({} verified).", list.len(), resolved, verified)
            })
        }
        "continue" | "resume" => session
            .request("continue", json!({"threadId": thread_id}))
            .map(|body| {
                if args.get("wait_stopped").and_then(Value::as_bool).unwrap_or(false) {
                    if let Some(ev) = session.wait_event("stopped", Duration::from_secs(5)) {
                        return format!("DAP stopped: {}", compact_json(ev.get("body").unwrap_or(&Value::Null)));
                    }
                }
                format!("DAP continue: {}", compact_json(&body))
            }),
        "next" | "step_over" => session
            .request("next", json!({"threadId": thread_id}))
            .map(|_| format!("DAP next requested (thread {}).", thread_id)),
        "step_in" => session
            .request("stepIn", json!({"threadId": thread_id}))
            .map(|_| format!("DAP stepIn requested (thread {}).", thread_id)),
        "step_out" => session
            .request("stepOut", json!({"threadId": thread_id}))
            .map(|_| format!("DAP stepOut requested (thread {}).", thread_id)),
        "pause" => session
            .request("pause", json!({"threadId": thread_id}))
            .map(|_| format!("DAP pause requested (thread {}).", thread_id)),
        "threads" => session.request("threads", json!({})).map(|b| format_threads(&b)),
        "stack_trace" => session
            .request(
                "stackTrace",
                json!({"threadId": thread_id, "startFrame": 0, "levels": 20}),
            )
            .map(|b| format_stack_trace(&b)),
        "scopes" => {
            let frame_id = args.get("frame_id").and_then(Value::as_i64).unwrap_or(1);
            session
                .request("scopes", json!({"frameId": frame_id}))
                .map(|b| format_named_list(&b, "scopes", "name", "variablesReference"))
        }
        "variables" => {
            let reference = args
                .get("variables_reference")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            session
                .request("variables", json!({"variablesReference": reference}))
                .map(|b| format_named_list(&b, "variables", "name", "variablesReference"))
        }
        "evaluate" => {
            let expression = get_str_alias(args, &["expression", "symbol", "query"]);
            if expression.trim().is_empty() {
                return "DAP error: op='evaluate' needs `expression`.".to_string();
            }
            let mut req = json!({"expression": expression, "context": "repl"});
            if let Some(frame) = args.get("frame_id").and_then(Value::as_i64) {
                req["frameId"] = json!(frame);
            }
            session.request("evaluate", req).map(|b| {
                b.get("result")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| compact_json(&b))
            })
        }
        other => Err(format!(
            "unknown DAP op `{}` (use launch|attach|status|disconnect|set_breakpoints|continue|next|step_in|step_out|pause|threads|stack_trace|scopes|variables|evaluate)",
            other
        )),
    };
    match result {
        Ok(text) => text,
        Err(e) => format!("DAP error: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_DAP_LOCK: Mutex<()> = Mutex::new(());

    fn temp_project(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spavn-dap-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".spavn")).unwrap();
        dir
    }

    #[test]
    fn dap_client_roundtrip_with_fake_adapter() {
        let _guard = TEST_DAP_LOCK.lock().unwrap();
        let dir = temp_project("fake");
        let adapter = dir.join("fake_adapter.py");
        fs::write(
            &adapter,
            r#"import json, sys
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode().split(":", 1)
        headers[k.strip().lower()] = v.strip()
    body = sys.stdin.buffer.read(int(headers["content-length"]))
    return json.loads(body)
def send(obj):
    data = json.dumps(obj).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    cmd = msg.get("command")
    seq = msg.get("seq")
    if cmd == "initialize":
        send({"seq": 1, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
        send({"seq": 2, "type": "event", "event": "initialized", "body": {}})
    elif cmd in ("launch", "attach", "configurationDone", "disconnect"):
        send({"seq": 3, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
        if cmd == "disconnect":
            break
    elif cmd == "threads":
        send({"seq": 4, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {"threads": [{"id": 1, "name": "main"}]}})
    elif cmd == "evaluate":
        send({"seq": 5, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {"result": "42"}})
    else:
        send({"seq": 6, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
"#,
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/dap.json"),
            json!({"adapters": {"fake": {"command": crate::config::python_bin(), "args": [adapter.to_string_lossy()]}}})
                .to_string(),
        )
        .unwrap();
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let launch = exec_dap(
            &mut ctx,
            &json!({"op": "launch", "adapter": "fake", "program": "x"}),
        );
        assert!(launch.contains("DAP launch started"), "{launch}");
        let threads = exec_dap(&mut ctx, &json!({"op": "threads"}));
        assert!(threads.contains("thread 1: main"), "{threads}");
        let eval = exec_dap(&mut ctx, &json!({"op": "evaluate", "expression": "1+1"}));
        assert_eq!(eval, "42");
        // Ensure a stuck session never leaks into other tests.
        let _ = fs::remove_file(dir.join("fake_adapter.py"));
        let disc = exec_dap(&mut ctx, &json!({"op": "disconnect"}));
        assert!(disc.contains("disconnected"), "{disc}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dap_socket_mode_auto_discovers_announced_port() {
        let _guard = TEST_DAP_LOCK.lock().unwrap();
        let dir = temp_project("sock");
        let adapter = dir.join("fake_tcp_adapter.py");
        fs::write(
            &adapter,
            r#"import json, socket
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(1)
print(f"DAP server listening at {srv.getsockname()[0]}:{srv.getsockname()[1]}", flush=True)
conn, _ = srv.accept()
f = conn.makefile("rb")
def read_msg():
    headers = {}
    while True:
        line = f.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode().split(":", 1)
        headers[k.strip().lower()] = v.strip()
    body = f.read(int(headers["content-length"]))
    return json.loads(body)
def send(obj):
    data = json.dumps(obj).encode()
    conn.sendall(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
while True:
    msg = read_msg()
    if msg is None:
        break
    cmd = msg.get("command")
    seq = msg.get("seq")
    if cmd == "initialize":
        send({"seq": 1, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
        send({"seq": 2, "type": "event", "event": "initialized", "body": {}})
    elif cmd == "threads":
        send({"seq": 3, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {"threads": [{"id": 7, "name": "tcp-main"}]}})
    elif cmd == "disconnect":
        send({"seq": 4, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
        break
    else:
        send({"seq": 5, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
"#,
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/dap.json"),
            json!({"adapters": {"fake_tcp": {
                "command": crate::config::python_bin(),
                "args": [adapter.to_string_lossy()],
                "connectMode": "socket"
            }}})
            .to_string(),
        )
        .unwrap();
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let launch = exec_dap(
            &mut ctx,
            &json!({"op": "launch", "adapter": "fake_tcp", "program": "x"}),
        );
        assert!(launch.contains("DAP launch started"), "{launch}");
        let threads = exec_dap(&mut ctx, &json!({"op": "threads"}));
        assert!(threads.contains("thread 7: tcp-main"), "{threads}");
        let disc = exec_dap(&mut ctx, &json!({"op": "disconnect"}));
        assert!(disc.contains("disconnected"), "{disc}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_adapter_roundtrip() {
        let _guard = TEST_DAP_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "spavn-dap-unix-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".spavn")).unwrap();
        let adapter = dir.join("fake_unix.py");
        fs::write(
            &adapter,
            r#"import json, socket, sys
path = sys.argv[sys.argv.index("--socket") + 1]
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(path)
srv.listen(1)
conn, _ = srv.accept()
f = conn.makefile("rwb")
def read_msg():
    headers = {}
    while True:
        line = f.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode().split(":", 1)
        headers[k.strip().lower()] = v.strip()
    body = f.read(int(headers["content-length"]))
    return json.loads(body)
def send(obj):
    data = json.dumps(obj).encode()
    f.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    f.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    cmd = msg.get("command")
    seq = msg.get("seq")
    if cmd == "initialize":
        send({"seq": 1, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
        send({"seq": 2, "type": "event", "event": "initialized", "body": {}})
    elif cmd == "threads":
        send({"seq": 3, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {"threads": [{"id": 9, "name": "unix-main"}]}})
    elif cmd == "disconnect":
        send({"seq": 4, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
        break
    else:
        send({"seq": 5, "type": "response", "request_seq": seq, "success": True, "command": cmd, "body": {}})
"#,
        )
        .unwrap();
        fs::write(
            dir.join(".spavn/dap.json"),
            json!({"adapters": {"fake_unix": {
                "command": crate::config::python_bin(),
                "args": [adapter.to_string_lossy()],
                "connectMode": "unix"
            }}})
            .to_string(),
        )
        .unwrap();
        let mut ctx = crate::tools::ToolContext::new(
            crate::tools::AccessMode::Sovereign,
            "local".to_string(),
            dir.clone(),
            crate::spavn_engine::AgentPhase::Code,
        );
        let launch = exec_dap(
            &mut ctx,
            &json!({"op": "launch", "adapter": "fake_unix", "program": "x"}),
        );
        assert!(launch.contains("DAP launch started"), "{launch}");
        let threads = exec_dap(&mut ctx, &json!({"op": "threads"}));
        assert!(threads.contains("thread 9: unix-main"), "{threads}");
        let disc = exec_dap(&mut ctx, &json!({"op": "disconnect"}));
        assert!(disc.contains("disconnected"), "{disc}");
        let _ = fs::remove_dir_all(&dir);
    }
}
