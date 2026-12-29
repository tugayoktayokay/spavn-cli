use super::*;

/// In-memory state of an opened file in an LSP session.
struct FileState {
    version: i64,
    mtime: Option<SystemTime>,
    content_hash: u64,
}

/// In-flight request id → channel awaiting its response.
type PendingMap = Arc<Mutex<HashMap<i64, mpsc::Sender<Result<Value, String>>>>>;

/// Persistent LSP client managing a running server child process.
pub struct LspClient {
    child: Mutex<Child>,
    stdin: Arc<Mutex<ChildStdin>>,
    next_id: AtomicI64,
    pending: PendingMap,
    pub(super) diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    pub(super) diag_notify: Arc<(Mutex<bool>, Condvar)>,
    open_files: Mutex<HashMap<String, FileState>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    active_progress: Arc<Mutex<HashSet<String>>>,
    pub workspace_root: PathBuf,
    pub server_cmd: String,
}

impl LspClient {
    /// Spawns a language server process, establishes stdio framing reader, and executes initialize handshake.
    pub fn spawn(
        server_bin: &Path,
        args: &[String],
        workspace_root: &Path,
    ) -> Result<Arc<Self>, String> {
        let mut cmd = Command::new(server_bin);
        cmd.args(args);
        cmd.current_dir(workspace_root);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        crate::tools::detach_console(&mut cmd);
        crate::tools::drop_inherited_fds(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn {}: {}", server_bin.display(), e))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to capture LSP stdout".to_string())?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open LSP stdin".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Failed to open LSP stderr".to_string())?;

        let stdin_arc = Arc::new(Mutex::new(stdin));
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics = Arc::new(Mutex::new(HashMap::new()));
        let diag_notify = Arc::new((Mutex::new(false), Condvar::new()));
        let stderr_tail = Arc::new(Mutex::new(Vec::with_capacity(4096)));
        let active_progress = Arc::new(Mutex::new(HashSet::new()));

        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let _stderr_reader = thread::Builder::new()
            .name("spavn-lsp-stderr".to_string())
            .spawn(move || {
                let mut chunk = [0u8; 1024];
                let mut reader = stderr;
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut buf) = stderr_tail_clone.lock() {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() > 4096 {
                            let drain_len = buf.len() - 4096;
                            buf.drain(..drain_len);
                        }
                    }
                }
            });

        let pending_clone = Arc::clone(&pending);
        let diagnostics_clone = Arc::clone(&diagnostics);
        let diag_notify_clone = Arc::clone(&diag_notify);
        let stdin_clone = Arc::clone(&stdin_arc);
        let stderr_tail_for_reader = Arc::clone(&stderr_tail);
        let active_progress_clone = Arc::clone(&active_progress);

        let _reader = thread::Builder::new()
            .name("spavn-lsp-reader".to_string())
            .spawn(move || {
                lsp_reader_loop(
                    stdout,
                    pending_clone,
                    diagnostics_clone,
                    diag_notify_clone,
                    stdin_clone,
                    stderr_tail_for_reader,
                    active_progress_clone,
                );
            });

        let client = Arc::new(Self {
            child: Mutex::new(child),
            stdin: stdin_arc,
            next_id: AtomicI64::new(1),
            pending,
            diagnostics,
            diag_notify,
            open_files: Mutex::new(HashMap::new()),
            stderr_tail,
            active_progress,
            workspace_root: workspace_root.to_path_buf(),
            server_cmd: server_bin.to_string_lossy().to_string(),
        });

        client.initialize()?;
        Ok(client)
    }

    /// Returns the most recent stderr output from the server process.
    pub fn get_stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .and_then(|b| String::from_utf8(b.clone()).ok())
            .unwrap_or_default()
    }

    /// Returns true if the language server has reported active workDoneProgress tokens (e.g. indexing).
    pub fn is_indexing(&self) -> bool {
        self.active_progress
            .lock()
            .map(|set| !set.is_empty())
            .unwrap_or(false)
    }

    /// Executes the LSP initialize handshake.
    fn initialize(&self) -> Result<(), String> {
        let root_uri = path_to_uri(&self.workspace_root);
        let folder_name = self
            .workspace_root
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "workspace".to_string());

        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [
                {
                    "uri": root_uri,
                    "name": folder_name
                }
            ],
            "capabilities": {
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "willSaveWaitUntil": false,
                        "didSave": false
                    },
                    "hover": {
                        "contentFormat": ["markdown", "plaintext"]
                    },
                    "definition": {
                        "dynamicRegistration": false,
                        "linkSupport": true
                    },
                    "references": {
                        "dynamicRegistration": false
                    },
                    "documentSymbol": {
                        "dynamicRegistration": false,
                        "hierarchicalDocumentSymbolSupport": true
                    },
                    "implementation": {
                        "dynamicRegistration": false,
                        "linkSupport": true
                    },
                    "typeDefinition": {
                        "dynamicRegistration": false,
                        "linkSupport": true
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true
                    }
                },
                // Without this servers never send `$/progress`, so `is_indexing()` could not
                // tell a still-indexing server from a settled empty answer.
                "window": {
                    "workDoneProgress": true
                },
                "workspace": {
                    "symbol": {
                        "dynamicRegistration": false
                    },
                    "configuration": true,
                    "workspaceFolders": true
                }
            }
        });

        // Cold start (e.g. rust-analyzer loading Cargo metadata) can take up to 45s.
        if let Err(e) = self.send_request("initialize", init_params, Duration::from_secs(45)) {
            let tail = self.get_stderr_tail();
            let err_detail = format_server_exit_error(&tail);
            return Err(format!("{}: {}", e, err_detail));
        }
        self.send_notification("initialized", json!({}))?;
        Ok(())
    }

    /// Sends a JSON-RPC request and blocks until a response is received or `timeout` expires.
    pub fn send_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| "LSP pending lock poisoned")?;
            pending.insert(id, tx);
        }

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        let msg_bytes =
            encode_lsp_message(&req).map_err(|e| format!("Failed to encode LSP request: {}", e))?;

        {
            let mut stdin = self.stdin.lock().map_err(|_| "LSP stdin lock poisoned")?;
            stdin
                .write_all(&msg_bytes)
                .map_err(|e| format!("Failed to write to LSP stdin: {}", e))?;
            stdin
                .flush()
                .map_err(|e| format!("Failed to flush LSP stdin: {}", e))?;
        }

        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut pending) = self.pending.lock() {
                    pending.remove(&id);
                }
                Err(format!(
                    "LSP request '{}' timed out after {:?}",
                    method, timeout
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Ok(mut pending) = self.pending.lock() {
                    pending.remove(&id);
                }
                Err(format!(
                    "LSP server disconnected during request '{}'",
                    method
                ))
            }
        }
    }

    /// Sends a JSON-RPC notification (no id, no response expected).
    pub fn send_notification(&self, method: &str, params: Value) -> Result<(), String> {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let msg_bytes = encode_lsp_message(&notif)
            .map_err(|e| format!("Failed to encode LSP notification: {}", e))?;

        let mut stdin = self.stdin.lock().map_err(|_| "LSP stdin lock poisoned")?;
        stdin
            .write_all(&msg_bytes)
            .map_err(|e| format!("Failed to write to LSP stdin: {}", e))?;
        stdin
            .flush()
            .map_err(|e| format!("Failed to flush LSP stdin: {}", e))?;
        Ok(())
    }

    /// Ensures the file is opened via `textDocument/didOpen`, or sends `textDocument/didChange` if modified.
    pub fn ensure_document_open(&self, uri: &str, file_path: &Path) -> Result<(), String> {
        let content = fs::read_to_string(file_path)
            .map_err(|e| format!("Failed to read {}: {}", file_path.display(), e))?;
        let mtime = fs::metadata(file_path).and_then(|m| m.modified()).ok();
        let content_hash = super::fnv1a_hash64(content.as_bytes());

        let mut open_files = self
            .open_files
            .lock()
            .map_err(|_| "open_files lock poisoned")?;
        if let Some(state) = open_files.get_mut(uri) {
            if state.mtime != mtime || state.content_hash != content_hash {
                state.version += 1;
                state.mtime = mtime;
                state.content_hash = content_hash;
                let version = state.version;
                drop(open_files);

                self.send_notification(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "version": version
                        },
                        "contentChanges": [
                            {
                                "text": content
                            }
                        ]
                    }),
                )?;
            }
        } else {
            let lang_id = language_id_for_path(file_path);
            open_files.insert(
                uri.to_string(),
                FileState {
                    version: 1,
                    mtime,
                    content_hash,
                },
            );
            drop(open_files);

            self.send_notification(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lang_id,
                        "version": 1,
                        "text": content
                    }
                }),
            )?;
        }
        Ok(())
    }

    /// Checks if the underlying server child process is still running.
    pub fn is_alive(&self) -> bool {
        if let Ok(mut child) = self.child.lock() {
            matches!(child.try_wait(), Ok(None))
        } else {
            false
        }
    }

    /// Gracefully sends shutdown and exit to the server.
    pub fn shutdown_best_effort(&self) {
        let _ = self.send_request("shutdown", Value::Null, Duration::from_secs(2));
        let _ = self.send_notification("exit", Value::Null);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown_best_effort();
    }
}

/// Formats server exit error, checking for missing rustup components.
pub(super) fn format_server_exit_error(stderr_tail: &str) -> String {
    let trimmed = stderr_tail.trim();
    if trimmed.is_empty() {
        return "LSP server process terminated unexpectedly".to_string();
    }
    if trimmed.contains("Unknown binary 'rust-analyzer'")
        || trimmed.contains("rustup component add")
    {
        return format!(
            "rustup proxy error: rust-analyzer component is not installed in the active toolchain. Run `rustup component add rust-analyzer`.\nstderr: {}",
            trimmed
        );
    }
    format!("LSP server process terminated: {}", trimmed)
}
/// Returns true if an LSP error is transient (e.g. content modified while indexing).
pub(super) fn is_transient_lsp_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("content modified")
        || lower.contains("cancelled")
        || lower.contains("canceled")
        || lower.contains("not initialized")
        || lower.contains("server is busy")
}

/// Background loop that reads from server stdout and routes responses/notifications.
pub(super) fn lsp_reader_loop(
    mut stdout: std::process::ChildStdout,
    pending: PendingMap,
    diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    diag_notify: Arc<(Mutex<bool>, Condvar)>,
    stdin: Arc<Mutex<ChildStdin>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    active_progress: Arc<Mutex<HashSet<String>>>,
) {
    let mut buf = Vec::with_capacity(32768);
    let mut chunk = [0u8; 8192];

    loop {
        loop {
            match decode_lsp_message(&mut buf) {
                Ok(Some(msg)) => {
                    handle_incoming_message(
                        &msg,
                        &pending,
                        &diagnostics,
                        &diag_notify,
                        &stdin,
                        &active_progress,
                    );
                }
                Ok(None) => break,
                Err(_) => {
                    // Skip ahead on corrupted framing bytes
                    if !buf.is_empty() {
                        buf.remove(0);
                    }
                }
            }
        }

        match stdout.read(&mut chunk) {
            Ok(0) => break, // EOF
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        }
    }

    // Process any remaining messages in buffer
    while let Ok(Some(msg)) = decode_lsp_message(&mut buf) {
        handle_incoming_message(
            &msg,
            &pending,
            &diagnostics,
            &diag_notify,
            &stdin,
            &active_progress,
        );
    }

    // Server process terminated: notify all pending callers with detailed stderr
    let tail = stderr_tail
        .lock()
        .ok()
        .and_then(|b| String::from_utf8(b.clone()).ok())
        .unwrap_or_default();
    let err_msg = format_server_exit_error(&tail);
    if let Ok(mut map) = pending.lock() {
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(err_msg.clone()));
        }
    }
}

/// Dispatches an incoming LSP message: correlations, server-to-client requests, and notifications.
pub(super) fn handle_incoming_message(
    msg: &Value,
    pending: &PendingMap,
    diagnostics: &Arc<Mutex<HashMap<String, Vec<Value>>>>,
    diag_notify: &Arc<(Mutex<bool>, Condvar)>,
    stdin: &Arc<Mutex<ChildStdin>>,
    active_progress: &Arc<Mutex<HashSet<String>>>,
) {
    let id_opt = msg.get("id").and_then(|v| v.as_i64());
    let method_opt = msg.get("method").and_then(|m| m.as_str());

    // 1. Response to client request (has ID, no method)
    if let (Some(id), None) = (id_opt, method_opt) {
        let tx_opt = if let Ok(mut map) = pending.lock() {
            map.remove(&id)
        } else {
            None
        };
        if let Some(tx) = tx_opt {
            if let Some(err) = msg.get("error") {
                let err_msg = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("LSP request returned an error");
                let _ = tx.send(Err(err_msg.to_string()));
            } else {
                let res = msg.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(Ok(res));
            }
        }
        return;
    }

    // 2. Server-to-client request (has ID and method)
    if let (Some(id), Some(method)) = (id_opt, method_opt) {
        let resp = match method {
            "workspace/configuration" => {
                let count = msg
                    .get("params")
                    .and_then(|p| p.get("items"))
                    .and_then(|it| it.as_array())
                    .map(|a| a.len())
                    .unwrap_or(1);
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": vec![Value::Null; count]
                })
            }
            "client/registerCapability" | "window/workDoneProgress/create" => {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": Value::Null
                })
            }
            _ => {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": Value::Null
                })
            }
        };

        if let Ok(bytes) = encode_lsp_message(&resp) {
            if let Ok(mut writer) = stdin.lock() {
                let _ = writer.write_all(&bytes);
                let _ = writer.flush();
            }
        }
        return;
    }

    // 3. Server notification (has method, no ID)
    if let Some(method) = method_opt {
        if method == "$/progress" {
            if let Some(params) = msg.get("params") {
                let token = params.get("token").map(|t| t.to_string());
                if let Some(tok) = token {
                    let kind = params
                        .get("value")
                        .and_then(|v| v.get("kind"))
                        .and_then(|k| k.as_str())
                        .unwrap_or("");
                    if let Ok(mut set) = active_progress.lock() {
                        if kind == "begin" {
                            set.insert(tok);
                        } else if kind == "end" {
                            set.remove(&tok);
                        }
                    }
                }
            }
        } else if method == "textDocument/publishDiagnostics" {
            if let Some(params) = msg.get("params") {
                if let Some(uri) = params.get("uri").and_then(|u| u.as_str()) {
                    let norm_key = normalize_uri(uri);
                    let diags = params
                        .get("diagnostics")
                        .and_then(|d| d.as_array())
                        .cloned()
                        .unwrap_or_default();
                    if let Ok(mut store) = diagnostics.lock() {
                        store.insert(norm_key, diags);
                    }
                    let (lock, cvar) = &**diag_notify;
                    if let Ok(mut flag) = lock.lock() {
                        *flag = true;
                        cvar.notify_all();
                    }
                }
            }
        }
    }
}
