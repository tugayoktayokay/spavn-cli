use super::*;

pub fn tool_definitions() -> Value {
    let cfg = crate::config::load_user_config();
    let mut mcp_names: Vec<String> = cfg.mcp_servers.keys().cloned().collect();
    mcp_names.sort();
    let mcp_hint = if mcp_names.is_empty() {
        "No MCP servers configured (`mcpServers` in `~/.spavn/config.json`).".to_string()
    } else {
        format!(
            "MCP servers: `{}`. Call with `op='mcp'`, `server=<name>` and no `tool` to list what a \
             server exposes, then again with `tool=<name>` and `arguments={{...}}` to run it.",
            mcp_names.join("`, `")
        )
    };
    let lsp_desc = format!(
        "Real Language Server Protocol client (`op=definition|references|hover|symbols|diagnostics|implementation|type_definition|workspace_symbol`) for Rust (rust-analyzer), TS/JS (typescript-language-server), Python (pyright), Go (gopls), C/C++ (clangd), with ripgrep heuristic fallback; also generic MCP client (`op='mcp'`). {}",
        mcp_hint
    );
    let mut val = json!([
        {
            "type": "function",
            "function": {
                "name": "read",
                "description": "Read a file, directory, `http(s)://` URL (web page or image decoded inline for vision), SQLite DB (`.db`/`.sqlite`), PDF, or local image. Text reads include a `[path#TAG]` snapshot tag for `edit(tag=...)`. Supports disjoint line ranges (`path:1-12,640-665`), tail lines (`path:-50`), JSON pointer queries (`file.json?q=.a.b`), and SQLite queries (`app.db?q=users`).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Local path, `<host>:/path`, or `http(s)://` URL/image; local paths may embed ranges (`src/x.rs:1-12,640-665`), tail (`log.txt:-50`), or query (`config.json?q=.a.b`, `data.db?q=users`)" },
                        "start_line": { "type": "integer", "description": "Start line (1-based)" },
                        "end_line": { "type": "integer", "description": "End line (1-based, inclusive)" },
                        "q": { "type": "string", "description": "Optional JSON pointer (`.a.b`) for `.json` or table/SQL query for `.db`/`.sqlite`" }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "edit",
                "description": "Replace `old_text` with `new_text`, or replace/insert by line range (`start_line`..`end_line`, `path:10-25`, or `insert_after_line` without `old_text`), apply in-memory multi-hunk `edits` with automatic line-delta tracking, or apply a cross-file atomic transaction via `files`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File to edit (single-file mode; supports inline `src/x.rs:10-25`)" },
                        "old_text": { "type": "string", "description": "Exact existing snippet (optional when `start_line`/`end_line` or `insert_after_line` is used)" },
                        "new_text": { "type": "string", "description": "Replacement snippet (single edit)" },
                        "start_line": { "type": "integer", "description": "1-based start line for token-free range replacement" },
                        "end_line": { "type": "integer", "description": "1-based inclusive end line for token-free range replacement" },
                        "insert_after_line": { "type": "integer", "description": "Insert `new_text` after this 1-based line (0 = top of file)" },
                        "tag": { "type": "string", "description": "Optional 4-hex snapshot tag from the latest `read` (`[path#TAG]`) or `edit`; rejects the edit if the file changed underneath" },
                        "edits": {
                            "type": "array",
                            "description": "Batch of hunks (`{old_text, new_text}` or `{start_line, end_line, new_text}` or `{insert_after_line, new_text}`) applied in-memory with auto line-delta tracking and single atomic disk write",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "old_text": { "type": "string" },
                                    "new_text": { "type": "string" },
                                    "start_line": { "type": "integer" },
                                    "end_line": { "type": "integer" },
                                    "insert_after_line": { "type": "integer" }
                                },
                                "required": ["new_text"]
                            }
                        },
                        "files": {
                            "type": "array",
                            "description": "Cross-file atomic transaction: array of `{path, new_text}` with either `old_text` or `start_line`/`end_line`/`insert_after_line` (plus optional `tag` from `[path#TAG]`), applied atomically across files with full rollback on error",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string" },
                                    "old_text": { "type": "string" },
                                    "new_text": { "type": "string" },
                                    "start_line": { "type": "integer" },
                                    "end_line": { "type": "integer" },
                                    "insert_after_line": { "type": "integer" },
                                    "tag": { "type": "string" }
                                },
                                "required": ["path", "new_text"]
                            }
                        }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "write",
                "description": "Create or overwrite a file (`<host>:/path` for a remote host). Keep new source files modular (prefer splitting modules over ~500 lines into focused files rather than emitting a 1500+ line monolith in one call).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Target path" },
                        "content": { "type": "string", "description": "Full file content" }
                    },
                    "required": ["path", "content"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "bash",
                "description": "Run a shell command or zero-quoting `py`/`js` script via stdin locally or on a configured remote host.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command, or raw Python/Node script when `lang` is `py` or `js`" },
                        "lang": { "type": "string", "enum": ["sh", "py", "js"], "description": "Optional runtime (`py` pipes `command` to `python3 -` via stdin with zero quote escaping; `js` pipes to `node -`)" },
                        "host": { "type": "string", "description": "Host alias (default: local)" },
                        "cwd": { "type": "string", "description": "Working directory" },
                        "timeout_sec": { "type": "integer", "description": "Hard kill timeout seconds (default 300, allowed 1..3600; 0 disables hard timeout)" },
                        "background": { "type": "boolean", "description": "Run detached; returns `bg_N` job ID, PID, and log path" },
                        "op": { "type": "string", "enum": ["run", "status", "wait", "list", "kill"], "description": "Background job control (`status`, `wait`, `list`, `kill`); omit for normal execution" },
                        "job_id": { "type": "string", "description": "Target `bg_N` or PID for `status`/`wait`/`kill`" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search",
                "description": "Case-insensitive regex/symbol content search across files (`;` joins multiple paths) with automatic Rust BM25+AST block semantic fallback when regex finds 0 matches. Supports `glob` filter, `case` sensitivity, and `context` lines.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Regex, symbol pattern, or natural-language/Turkish symbol query" },
                        "path": { "type": "string", "description": "File or `;`-separated directories to search (default `.`)" },
                        "glob": { "type": "string", "description": "Optional filename glob filter, e.g. `*.tsx` or `*.rs`" },
                        "case": { "type": "boolean", "description": "Case-sensitive match (default false)" },
                        "context": { "type": "integer", "description": "Surrounding context lines per match (0..8, default 0)" }
                    },
                    "required": ["pattern"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "glob",
                "description": "List files matching a glob, no content search. Skips node_modules/target/.git and dotfiles unless `hidden`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Glob, e.g. `**/*.rs`" },
                        "path": { "type": "string", "description": "Root dir (default `.`; supports `<host>:/path`)" },
                        "limit": { "type": "integer", "description": "Max files (default 100, cap 1000)" },
                        "hidden": { "type": "boolean", "description": "Include dotfiles" },
                        "host": { "type": "string", "description": "Host alias" }
                    },
                    "required": ["pattern"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory",
                "description": "Search or record persistent project/user memory and decisions.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["recall", "remember"], "description": "recall | remember" },
                        "query": { "type": "string", "description": "Query, or note text" },
                        "kind": { "type": "string", "enum": ["durum", "karar", "bilgi", "tercih", "not"], "description": "Record kind for remember" }
                    },
                    "required": ["op", "query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "skill",
                "description": "Load domain instructions from ~/.spavn/skills or ~/.claude/skills.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Skill name" }
                    },
                    "required": ["name"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "web",
                "description": "Web search (`op='search'`, built-in provider chain with fallback) or fetch a URL as Markdown (`op='fetch'`).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["search", "fetch"], "description": "search | fetch" },
                        "query": { "type": "string", "description": "Query, or URL" },
                        "url": { "type": "string", "description": "URL for op='fetch'" },
                        "limit": { "type": "integer", "description": "Max search results (default 8, max 20)" },
                        "recency": { "type": "string", "enum": ["day", "week", "month", "year"], "description": "Only results from this period" }
                    },
                    "required": ["op"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "subagent",
                "description": "Delegate investigations or code modifications to isolated sub-agents: one `task` or up to 8 `tasks` concurrently. Supports read-only `scout` (default) and full-capability `worker` agents in isolated worktrees.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string", "description": "The sub-question or modification objective" },
                        "context": { "type": "string", "description": "Shared file paths or background context" },
                        "expected_output": { "type": "string", "description": "Findings or changes to report" },
                        "kind": { "type": "string", "enum": ["scout", "worker"], "description": "Agent kind: 'scout' (read-only, default) or 'worker' (full tools in isolated git worktree)" },
                        "max_steps": { "type": "integer", "description": "Step budget (default 24 scout / 40 worker, max 80)" },
                        "model": { "type": "string", "description": "Model override, e.g. local | flash" },
                        "output_schema": { "type": "object", "description": "Optional JSON Schema that sub-agent(s) must satisfy via the `yield` tool" },
                        "tasks": {
                            "type": "array",
                            "description": "Up to 8 sub-tasks run concurrently",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "task": { "type": "string" },
                                    "context": { "type": "string" },
                                    "expected_output": { "type": "string" },
                                    "kind": { "type": "string", "enum": ["scout", "worker"] },
                                    "max_steps": { "type": "integer" },
                                    "model": { "type": "string" },
                                    "output_schema": { "type": "object", "description": "Optional JSON Schema that this sub-agent must satisfy via `yield`" }
                                },
                                "required": ["task"]
                            }
                        }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "lsp",
                "description": lsp_desc,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": [
                                "definition",
                                "references",
                                "hover",
                                "symbols",
                                "diagnostics",
                                "implementation",
                                "type_definition",
                                "workspace_symbol",
                                "signature_help",
                                "code_actions",
                                "formatting",
                                "rename",
                                "mcp"
                            ],
                            "description": "LSP or MCP operation to perform"
                        },
                        "path": { "type": "string", "description": "Target file or directory path relative to workspace root" },
                        "line": { "type": "integer", "description": "1-based line number for position-based ops (definition, references, hover)" },
                        "column": { "type": "integer", "description": "1-based column number (optional; computed automatically from `symbol` if omitted)" },
                        "symbol": { "type": "string", "description": "Target symbol or query string. For position ops, finds the symbol on `line` to calculate column. For definition/references without path/line, searches workspace symbols first." },
                        "timeout_sec": { "type": "integer", "description": "Timeout in seconds (e.g. wait time for diagnostics)" },
                        "server": { "type": "string", "description": "MCP server name (for op='mcp')" },
                        "tool": { "type": "string", "description": "MCP tool name (omit to list tools)" },
                        "arguments": { "type": "object", "description": "MCP JSON arguments" },
                        "new_name": { "type": "string", "description": "New symbol name for op='rename'" },
                        "apply": { "type": "boolean", "description": "Apply returned edits for code_actions/formatting/rename (formatting defaults true, others false)" },
                        "action_index": { "type": "integer", "description": "Code action index to apply when op='code_actions' and apply=true" },
                        "tab_size": { "type": "integer", "description": "Formatting tab size (default 4)" },
                        "insert_spaces": { "type": "boolean", "description": "Formatting: use spaces instead of tabs (default true)" }
                    },
                    "required": ["op"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "debug",
                "description": "Debug Adapter Protocol (DAP) client for configured adapters (`~/.spavn/dap.json` or `.spavn/dap.json`; defaults: gdb, lldb-dap, debugpy). Ops: launch, attach, status, disconnect, set_breakpoints, continue, next, step_in, step_out, pause, threads, stack_trace, scopes, variables, evaluate.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": [
                                "launch", "attach", "status", "disconnect",
                                "set_breakpoints", "continue", "next", "step_in",
                                "step_out", "pause", "threads", "stack_trace",
                                "scopes", "variables", "evaluate"
                            ]
                        },
                        "adapter": { "type": "string", "description": "Adapter name from dap.json (default: lldb-dap)" },
                        "program": { "type": "string", "description": "Program/executable to launch" },
                        "cwd": { "type": "string", "description": "Program working directory" },
                        "program_args": { "type": "array", "items": { "type": "string" }, "description": "Arguments passed to the debuggee" },
                        "stop_on_entry": { "type": "boolean", "description": "Stop at entry point" },
                        "arguments": { "type": "object", "description": "Adapter-specific launch/attach arguments" },
                        "path": { "type": "string", "description": "Source file for set_breakpoints" },
                        "lines": { "type": "array", "items": { "type": "integer" }, "description": "Breakpoint lines" },
                        "line": { "type": "integer", "description": "Single breakpoint line" },
                        "thread_id": { "type": "integer", "description": "DAP thread id (default 1)" },
                        "frame_id": { "type": "integer", "description": "Stack frame id for evaluate/scopes" },
                        "variables_reference": { "type": "integer", "description": "Scope/variable reference for variables" },
                        "expression": { "type": "string", "description": "Expression for evaluate" },
                        "wait_stopped": { "type": "boolean", "description": "For continue: wait for next stopped event up to 5s" }
                    },
                    "required": ["op"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "ast_grep",
                "description": "Structural AST code search and codemod rewrite powered by `sg` (ast-grep). Prefer over regex for syntax-aware multi-file refactors. Omit `rewrite` (or set `apply=false`) for read-only search/preview.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "AST pattern with metavariables, e.g. `foo($A, $B)`" },
                        "rewrite": { "type": "string", "description": "Optional replacement template, e.g. `bar($B, $A)`" },
                        "lang": { "type": "string", "description": "Optional language (rust, ts, tsx, js, python, go, cpp)" },
                        "path": { "type": "string", "description": "Target file or directory (default `.`)" },
                        "apply": { "type": "boolean", "description": "Apply rewrite in place when `rewrite` is set (default true; false = dry-run preview)" }
                    },
                    "required": ["pattern"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "ask",
                "description": "Ask the user a concise clarifying question with optional choices when a materially important tradeoff cannot be resolved from the repo. In non-interactive/headless mode, automatically returns `default`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "question": { "type": "string", "description": "Short, direct question for the user" },
                        "options": { "type": "array", "items": { "type": "string" }, "description": "2-5 concrete choices" },
                        "default": { "type": "string", "description": "Recommended default used if the user presses Enter or in headless mode" }
                    },
                    "required": ["question"]
                }
            }
        }
    ]);
    if let Some(arr) = val.as_array_mut() {
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "eval",
                "description": "Run code in a persistent stateful Python (`py`) or JavaScript (`js`) kernel with built-in workspace preludes (`read`, `write`, `edit`, `sh`, `search`, `glob`, `find`, `memory`, `browser`, `computer`, `tool.<name>(args)` — `await` in JS). Variables, imports, and functions persist across calls until `reset: true`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "language": { "type": "string", "enum": ["py", "js"], "description": "Kernel language: `py` (Python 3) or `js` (Node/Bun)" },
                        "code": { "type": "string", "description": "Code cell to execute in the persistent kernel" },
                        "reset": { "type": "boolean", "description": "Restart the kernel before running (clears state)" },
                        "timeout_sec": { "type": "integer", "description": "Cell deadline in seconds (default 30, max 300)" }
                    },
                    "required": ["language", "code"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "browser",
                "description": "Persistent headless Chrome/Chromium browser session (keeps cookies, login state, DOM, console/network buffers, and tabs across turns until `op='close'` or `reset: true`). Supports `open`/`text`, `screenshot`, `eval_js`, `a11y`/`snapshot`, `console`, `network`, `hover`, `type`, `press_key`, `select`, `wait_for`, `tabs`/`new_tab`/`switch_tab`/`close_tab`, and `close`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["open", "text", "screenshot", "eval_js", "a11y", "snapshot", "console", "network", "hover", "type", "press_key", "select", "wait_for", "tabs", "new_tab", "switch_tab", "close_tab", "close"], "description": "Browser action" },
                        "url": { "type": "string", "description": "Target `http(s)://` URL (public or localhost dev server; optional once a tab is already open)" },
                        "selector": { "type": "string", "description": "Optional CSS selector (text extract, hover, type, select, wait_for)" },
                        "click": { "type": "string", "description": "Optional CSS selector to click before reading/screenshotting" },
                        "fill": { "type": "object", "properties": { "selector": { "type": "string" }, "value": { "type": "string" } }, "description": "Optional input field to fill before clicking/reading" },
                        "text": { "type": "string", "description": "Text for `type`, option for `select`, or substring for `wait_for`" },
                        "key": { "type": "string", "description": "Key name for `press_key` (Enter, Tab, Escape, Backspace, ArrowDown, ...)" },
                        "target_id": { "type": "string", "description": "Tab id/index/URL substring for `switch_tab` / `close_tab`" },
                        "clear": { "type": "boolean", "description": "Clear captured buffer on `console` / `network`" },
                        "failed_only": { "type": "boolean", "description": "Only failed or HTTP >=400 requests for `network`" },
                        "script": { "type": "string", "description": "JavaScript expression to evaluate when `op='eval_js'`" },
                        "width": { "type": "integer", "description": "Viewport width (default 1280)" },
                        "height": { "type": "integer", "description": "Viewport height (default 900)" },
                        "wait_ms": { "type": "integer", "description": "Wait time after navigation or wait_for timeout in ms (default 2000)" },
                        "reset": { "type": "boolean", "description": "Restart the persistent browser profile cleanly before running" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "find",
                "description": "Ranked behavioral code discovery across the workspace. Describe the behavior in plain language (`query`) plus optional verbatim `keywords` and `path` to get ranked `path:start-end (score) snippet` hits ready for `read`. Use before blind grepping when file/symbol locations are unknown.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Plain-language description of the behavior or feature to locate" },
                        "keywords": { "type": "array", "items": { "type": "string" }, "description": "Optional verbatim symbols or terms likely present in implementing files" },
                        "path": { "type": "string", "description": "Optional directory or file scope (defaults to workspace root)" },
                        "limit": { "type": "integer", "description": "Maximum ranked hits to return (default 10, max 25)" }
                    },
                    "required": ["query"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "computer",
                "description": "Desktop automation: screenshot, Unicode typing, keys/modifiers, click/move/scroll, paste. Native backends: macOS CoreGraphics CGEvent/CGDisplayCapture, Windows Win32 SendInput/keybd_event/clipboard, Linux X11 XTest/XWarpPointer.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["screenshot", "type", "key", "click", "double_click", "right_click", "move", "scroll", "paste"] },
                        "text": { "type": "string", "description": "Text for type/paste" },
                        "key": { "type": "string", "description": "Key name or numeric key code" },
                        "modifiers": { "type": "array", "items": { "type": "string" }, "description": "Modifiers for key: command, shift, option, control" },
                        "x": { "type": "integer", "description": "Screen x coordinate" },
                        "y": { "type": "integer", "description": "Screen y coordinate" },
                        "dx": { "type": "integer", "description": "Horizontal scroll amount" },
                        "dy": { "type": "integer", "description": "Vertical scroll amount" },
                        "path": { "type": "string", "description": "Screenshot output path (default ~/.spavn/shots/computer-*.png)" }
                    },
                    "required": ["op"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "tts",
                "description": "Text-to-speech. Uses an OpenAI-compatible /audio/speech endpoint (SPAVN_TTS_API_KEY or OPENAI_API_KEY; base URL from SPAVN_TTS_API_URL / OPENAI_BASE_URL / OPENAI_API_BASE) and saves audio to `path`; on macOS falls back to `say` when the API is unavailable.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "Text to speak" },
                        "voice": { "type": "string", "description": "Voice name (e.g. alloy, or a macOS say voice)" },
                        "model": { "type": "string", "description": "Speech model (default tts-1)" },
                        "format": { "type": "string", "description": "Audio format: mp3, wav, opus, aac, flac (default from output extension or mp3)" },
                        "rate": { "type": "integer", "description": "Words per minute (macOS say fallback)" },
                        "path": { "type": "string", "description": "Optional output file path" },
                        "output_path": { "type": "string", "description": "Alias for path" }
                    },
                    "required": ["text"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "generate_image",
                "description": "Generate image(s) via an OpenAI-compatible /images/generations endpoint. Requires SPAVN_IMAGE_API_KEY or OPENAI_API_KEY; base URL from SPAVN_IMAGE_API_URL / OPENAI_BASE_URL / OPENAI_API_BASE (default https://api.openai.com/v1).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string", "description": "Image prompt" },
                        "model": { "type": "string", "description": "Image model (default dall-e-3)" },
                        "size": { "type": "string", "description": "Image size (default 1024x1024)" },
                        "n": { "type": "integer", "description": "Number of images (default 1)" },
                        "path": { "type": "string", "description": "Output path for single image (png)" }
                    },
                    "required": ["prompt"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "checkpoint",
                "description": "Save/list/delete a workspace snapshot under ~/.spavn/checkpoints/<project>/ (tar.gz; excludes .git, .spavn, target, node_modules).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["create", "list", "delete", "clean"], "description": "Operation (default create); clean removes the files kept from the last rewind" },
                        "id": { "type": "string", "description": "Checkpoint id/name (delete needs the exact id)" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "rewind",
                "description": "Restore the workspace to a saved checkpoint (latest when id is omitted). Saves a pre-rewind safety checkpoint; preserves top-level .git, .spavn, target, node_modules and the .git of nested repositories. Stop dev servers and databases that write into the workspace first.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Checkpoint id or unique substring (default: latest non-safety checkpoint)" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "todo",
                "description": "Track a structured task list shown in the HUD and compaction handoffs. Ops: view, init (replace with `tasks`), append, start, done, pending, rm, clear. Tasks may be strings or `{content, status}` objects (`pending|in_progress|completed`).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["view", "init", "append", "start", "done", "pending", "rm", "clear"], "description": "Todo operation (default: view, or init when tasks are supplied)" },
                        "tasks": { "type": "array", "items": { "type": "string" }, "description": "Task list for op='init' or op='append'" },
                        "items": { "type": "array", "items": { "type": "string" }, "description": "Alias for `tasks`" },
                        "task": { "type": "string", "description": "Single task title for op='append' or text to match for start/done/rm" },
                        "index": { "type": "integer", "description": "1-based task index for start/done/pending/rm" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "archive",
                "description": "Read-only access to SPAVN's past session history (`~/.spavn/sessions/`). Use `op='sessions'` to list recent sessions, `op='search'` to search past turns, `op='transcript'` to read a compact turn-by-turn transcript of one session within a char budget, or `op='stats'` to inspect tool call and error rates across recent sessions.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["sessions", "search", "transcript", "stats"], "description": "Archive operation (default: `sessions`)" },
                        "query": { "type": "string", "description": "Filter/search text for `sessions` or `search`" },
                        "session_id": { "type": "string", "description": "Session ID or prefix for `transcript` (defaults to newest session)" },
                        "last_turns": { "type": "integer", "description": "Optional: only render the last N turns in `transcript`" },
                        "budget": { "type": "integer", "description": "Max characters for `transcript` (default 6000, max 40000)" },
                        "limit": { "type": "integer", "description": "Max sessions/hits to return (default 15, max 100)" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "context_notes",
                "description": "Read or replace the current session's persistent context notes. Notes survive compaction and are injected into the system prompt; omit `text` to read, or pass `text` to replace (empty string clears).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "Replacement notes (max 16384 UTF-8 bytes); omit to read current notes" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "new_context",
                "description": "Request a fresh context window after the current turn. SPAVN archives, compacts and continues with a clean handoff.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "wait",
                "description": "Wait for a background bash job started in this session. Omit `job_id` to wait for the newest running job.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "Background job id (`bg_N`) or PID" },
                        "timeout_sec": { "type": "integer", "description": "Maximum seconds to wait (default 300, max 3600)" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "manage_skill",
                "description": "Create, update or delete a managed skill under ~/.spavn/skills with OMP-style frontmatter.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["create", "update", "delete"] },
                        "name": { "type": "string", "description": "kebab-case skill name" },
                        "description": { "type": "string", "description": "One-line description (required for create/update)" },
                        "body": { "type": "string", "description": "SKILL.md body in markdown, no frontmatter (required for create/update)" }
                    },
                    "required": ["action", "name"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "retain",
                "description": "Store important facts in long-term project memory (SPAVN pins). Each item is injected into future system prompts.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "items": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "content": { "type": "string" },
                                    "context": { "type": "string" },
                                    "scope": { "type": "string", "enum": ["project", "global"] }
                                },
                                "required": ["content"]
                            }
                        },
                        "content": { "type": "string", "description": "Single-memory shorthand" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "recall",
                "description": "Search long-term project memory (pins and knowledge artifacts) for relevant prior context.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Natural language search query" }
                    },
                    "required": ["query"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "reflect",
                "description": "Synthesize an answer from long-term project memory.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Question to answer" },
                        "context": { "type": "string", "description": "Optional context" }
                    },
                    "required": ["query"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "memory_edit",
                "description": "Update, forget or invalidate a stored memory (project pin id from recall).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["update", "forget", "invalidate"] },
                        "id": { "type": "string", "description": "Memory/pin id from recall output" },
                        "content": { "type": "string", "description": "Replacement content for update" },
                        "importance": { "type": "number", "description": "Optional importance (reserved)" }
                    },
                    "required": ["op", "id"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "learn",
                "description": "Capture a reusable lesson in long-term memory and optionally create/update a managed skill.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "memory": { "type": "string", "description": "Durable, self-contained lesson" },
                        "context": { "type": "string" },
                        "scope": { "type": "string", "enum": ["project", "global"] },
                        "skill": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "enum": ["create", "update"] },
                                "name": { "type": "string" },
                                "description": { "type": "string" },
                                "body": { "type": "string" }
                            }
                        }
                    },
                    "required": ["memory"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "think",
                "description": "Record private scratchpad thoughts (not shown to the user).",
                "parameters": {
                    "type": "object",
                    "properties": { "thoughts": { "type": "string" } },
                    "required": ["thoughts"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "goal",
                "description": "Create, inspect or update the current session goal.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["create", "get", "complete", "pause", "resume", "drop"] },
                        "objective": { "type": "string" },
                        "token_budget": { "type": "integer" }
                    },
                    "required": ["op"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "commit",
                "description": "Selective git commit in a shared worktree using an isolated GIT_INDEX_FILE. Commits ONLY agent-touched files (or an explicit `paths` subset), leaving other staged/unstaged work untouched. Use `op: \"draft\"` to preview or `op: \"commit\"` with `subject`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["draft", "commit"] },
                        "subject": { "type": "string", "description": "Commit subject line (required for op=commit)" },
                        "body": { "type": "string", "description": "Optional commit body" },
                        "paths": { "type": "array", "items": { "type": "string" }, "description": "Optional subset of paths to commit (defaults to files edited in this session)" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "ast_edit",
                "description": "Structural AST codemod rewrite powered by `sg` (ast-grep). Same engine as `ast_grep`; requires `rewrite` and applies by default.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "AST pattern with metavariables, e.g. `foo($A, $B)`" },
                        "rewrite": { "type": "string", "description": "Replacement template, e.g. `bar($B, $A)`" },
                        "lang": { "type": "string", "description": "Optional language (rust, ts, tsx, js, python, go, cpp)" },
                        "path": { "type": "string", "description": "Target file or directory (default `.`)" },
                        "apply": { "type": "boolean", "description": "Apply rewrite in place (default true; false = dry-run preview)" }
                    },
                    "required": ["pattern", "rewrite"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "security_scan",
                "description": "Run SPAVN's local security scanner (offline secret/credential patterns plus optional external scanners) and write a JSON report under ~/.spavn/security/.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["preflight", "start", "status", "cancel", "validate"] },
                        "plan_id": { "type": "string" },
                        "operation_id": { "type": "string" },
                        "target_kind": { "type": "string", "enum": ["repository", "scoped_path", "ref_diff", "working_tree"] },
                        "include_paths": { "type": "array", "items": { "type": "string" } },
                        "exclude_paths": { "type": "array", "items": { "type": "string" } },
                        "base_revision": { "type": "string" },
                        "head_revision": { "type": "string" },
                        "output_root": { "type": "string" },
                        "finding_id": { "type": "string" },
                        "validation_status": { "type": "string", "enum": ["unvalidated", "validated", "rejected", "partial", "error"] },
                        "validation_summary": { "type": "string" }
                    }
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "video_read",
                "description": "Inspect a local video: `action=metadata` probes duration/fps/audio via ffprobe; `action=read` extracts frame images (and optional audio) via ffmpeg into ~/.spavn/videos/ for multimodal reading.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["metadata", "read"] },
                        "path": { "type": "string", "description": "Local video file path" },
                        "video_id": { "type": "string", "description": "Alias for path when a video was attached by path" },
                        "start_seconds": { "type": "number" },
                        "end_seconds": { "type": "number" },
                        "modalities": { "type": "array", "items": { "type": "string", "enum": ["frames", "audio"] } },
                        "frames": {
                            "type": "object",
                            "properties": {
                                "fps": { "type": "number" },
                                "size": { "type": "object", "properties": { "width": { "type": "integer" }, "height": { "type": "integer" } } }
                            }
                        },
                        "compression": { "type": ["number", "null"] }
                    },
                    "required": ["action"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "github",
                "description": "Query and act on GitHub repositories, issues, PRs, code search and Actions runs via the `gh` CLI.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["repo_view", "file_read", "pr_create", "pr_update", "pr_checkout", "pr_push", "search_issues", "search_prs", "search_code", "search_commits", "search_repos", "run_watch"] },
                        "repo": { "type": "string" }, "branch": { "type": "string" }, "path": { "type": "string" },
                        "pr": { "type": "string" }, "force": { "type": "boolean" }, "forceWithLease": { "type": "boolean" },
                        "title": { "type": "string" }, "body": { "type": "string" }, "base": { "type": "string" }, "head": { "type": "string" },
                        "draft": { "type": "boolean" }, "fill": { "type": "boolean" }, "state": { "type": "string", "enum": ["open", "closed"] },
                        "query": { "type": "string" }, "since": { "type": "string" }, "until": { "type": "string" },
                        "dateField": { "type": "string", "enum": ["created", "updated"] }, "limit": { "type": "integer" },
                        "run": { "type": "string" }, "tail": { "type": "integer" }
                    },
                    "required": ["op"]
                }
            }
        }));
        arr.push(json!({
            "type": "function",
            "function": {
                "name": "gitlab",
                "description": "Query and act on GitLab projects, issues, merge requests, code search and CI pipelines via the `glab` CLI.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ["repo_view", "file_read", "issue_view", "mr_create", "mr_update", "mr_checkout", "mr_push", "mr_discussions", "mr_note", "search_mrs", "search_issues", "search_code", "search_commits", "search_projects", "pipeline_list", "pipeline_view", "job_log"] },
                        "repo": { "type": "string" }, "ref": { "type": "string" }, "path": { "type": "string" }, "mr": { "type": "string" }, "issue": { "type": "string" },
                        "title": { "type": "string" }, "body": { "type": "string" }, "sourceBranch": { "type": "string" }, "targetBranch": { "type": "string" },
                        "draft": { "type": "boolean" }, "fill": { "type": "boolean" }, "query": { "type": "string" }, "limit": { "type": "integer" },
                        "pipeline": { "type": "string" }, "job": { "type": "string" }, "tail": { "type": "integer" }
                    },
                    "required": ["op"]
                }
            }
        }));
        let mut mcp_tools = discover_configured_mcp_tools();
        mcp_tools.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        for mcp in mcp_tools {
            arr.push(json!({
                "type": "function",
                "function": {
                    "name": mcp.qualified_name,
                    "description": mcp.description,
                    "parameters": mcp.input_schema
                }
            }));
        }
    }
    val
}

static TOOL_DEFS_CACHE: std::sync::Mutex<[Option<Value>; 2]> = std::sync::Mutex::new([None, None]);

pub(crate) fn invalidate_tool_schema_cache() {
    if let Ok(mut slot) = TOOL_DEFS_CACHE.lock() {
        *slot = [None, None];
    }
}

pub fn tool_definitions_for_phase(phase: crate::spavn_engine::AgentPhase) -> Value {
    // The schema shape only changes with the phase, so build it once per phase instead of
    // re-serializing 6.7 KB of JSON on every model request.
    let idx = usize::from(phase == crate::spavn_engine::AgentPhase::Plan);
    if let Ok(mut slot) = TOOL_DEFS_CACHE.lock() {
        if let Some(hit) = slot[idx].as_ref() {
            return hit.clone();
        }
        let built = build_tool_definitions_for_phase(phase);
        slot[idx] = Some(built.clone());
        return built;
    }
    build_tool_definitions_for_phase(phase)
}

/// Local-LLM-aware tool schema selector.
///
/// Cloud frontier models get the full tool inventory. Local models (`is_local == true`) get the
/// 8 core tools (`read`, `edit`, `write`, `bash`, `search`, `glob`, `web`, `memory`) by default
/// so they can always search the web and query Second Brain memory without breaking KV-cache
/// prefix across turns, plus domain tools (`skill`, `subagent`, `lsp`) when requested.
pub fn tool_definitions_for_turn(
    phase: crate::spavn_engine::AgentPhase,
    is_local: bool,
    user_prompt: &str,
) -> Value {
    let mut ephemeral = std::collections::BTreeSet::new();
    tool_definitions_for_turn_with_session(phase, is_local, user_prompt, &mut ephemeral)
}

/// Session-aware tool definition builder.
///
/// For local models (`llama-server`), mutating the `tools` array back and forth between turns
/// invalidates the entire KV prefix cache and forces a full prompt re-prefill. To preserve KV
/// locality while still keeping the schema compact:
/// 1. Core coding intelligence (`find`, `lsp`) is always included so local models never fly blind.
/// 2. Optional tools unlocked by a prompt (`browser`, `eval`, `subagent`, etc.) are recorded in
///    `unlocked_local_tools` monotonically — once unlocked in a session, they stay present so the
///    prefix never shrinks or churns across subsequent turns.
/// 3. The local `edit` schema exposes atomic multi-hunk `edits: [{old_text, new_text}]` alongside
///    single-hunk `old_text`/`new_text` (still omitting error-prone line-number spans).
pub fn tool_definitions_for_turn_with_session(
    phase: crate::spavn_engine::AgentPhase,
    is_local: bool,
    user_prompt: &str,
    unlocked_local_tools: &mut std::collections::BTreeSet<String>,
) -> Value {
    let cwd = std::env::current_dir().unwrap_or_default();
    tool_definitions_for_turn_with_session_in(
        phase,
        is_local,
        user_prompt,
        unlocked_local_tools,
        &cwd,
    )
}

/// Structural check: true when `cwd` looks like a web/UI workspace (web manifest or UI
/// templates/assets in root or standard web subdirectories). Bounded and fast (<1ms) so
/// local models get `browser` based on project structure rather than prompt wording.
fn workspace_has_web_ui(cwd: &std::path::Path) -> bool {
    const MANIFESTS: &[&str] = &[
        "package.json",
        "index.html",
        "vite.config.ts",
        "vite.config.js",
        "next.config.js",
        "next.config.mjs",
        "next.config.ts",
        "nuxt.config.ts",
        "svelte.config.js",
        "astro.config.mjs",
    ];
    if MANIFESTS.iter().any(|f| cwd.join(f).is_file()) {
        return true;
    }
    const UI_EXTS: &[&str] = &["html", "htm", "css", "scss", "jsx", "tsx", "vue", "svelte"];
    let has_ui_file = |dir: &std::path::Path| -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.take(64).flatten().any(|e| {
            let p = e.path();
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| UI_EXTS.iter().any(|u| ext.eq_ignore_ascii_case(u)))
        })
    };
    if has_ui_file(cwd) {
        return true;
    }
    const WEB_DIRS: &[&str] = &[
        "static",
        "templates",
        "public",
        "src",
        "app",
        "web",
        "frontend",
        "ui",
        "client",
        "pages",
        "components",
    ];
    WEB_DIRS
        .iter()
        .map(|d| cwd.join(d))
        .any(|d| d.is_dir() && has_ui_file(&d))
}

/// Same as [`tool_definitions_for_turn_with_session`] but resolves project
/// extensions from an explicit workspace directory (spavn's process cwd is not
/// necessarily the project root).
pub fn tool_definitions_for_turn_with_session_in(
    phase: crate::spavn_engine::AgentPhase,
    is_local: bool,
    user_prompt: &str,
    unlocked_local_tools: &mut std::collections::BTreeSet<String>,
    cwd: &std::path::Path,
) -> Value {
    let mut base = tool_definitions_for_phase(phase);
    let mut ext_tools = crate::hooks::extension_tool_definitions(cwd);
    ext_tools.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });
    if !ext_tools.is_empty() {
        if let Value::Array(items) = &mut base {
            for tool in ext_tools {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let exists = items.iter().any(|it| {
                    it.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        == Some(name)
                });
                if !exists {
                    items.push(json!({"type": "function", "function": tool}));
                }
            }
        }
    }
    if !is_local {
        return base;
    }
    let lower = user_prompt.to_lowercase();
    if lower.contains('@') || lower.contains("skill") || lower.contains("yetenek") {
        unlocked_local_tools.insert("skill".to_string());
    }
    if lower.contains("subagent")
        || lower.contains("alt ajan")
        || lower.contains("paralel")
        || lower.contains("worker")
        || lower.contains("scout")
        || lower.contains("delegate")
    {
        unlocked_local_tools.insert("subagent".to_string());
    }
    if lower.contains("mcp") {
        unlocked_local_tools.insert("mcp__".to_string());
    }
    if lower.contains("ast")
        || lower.contains("codemod")
        || lower.contains("refactor")
        || lower.contains("ast-grep")
        || lower.contains("ast_grep")
    {
        unlocked_local_tools.insert("ast_grep".to_string());
        unlocked_local_tools.insert("ast_edit".to_string());
    }
    if lower.contains("eval")
        || lower.contains("python")
        || lower.contains(".py")
        || lower.contains("csv")
        || lower.contains("repl")
        || lower.contains("sql")
    {
        unlocked_local_tools.insert("eval".to_string());
    }
    if workspace_has_web_ui(cwd)
        || lower.contains("browser")
        || lower.contains("screenshot")
        || lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("localhost:")
        || lower.contains("127.0.0.1:")
        || lower.contains(".html")
        || lower.contains("cdp")
        || lower.contains("playwright")
    {
        unlocked_local_tools.insert("browser".to_string());
    }
    if lower.contains("archive")
        || lower.contains("session")
        || lower.contains("history")
        || lower.contains("transcript")
        || lower.contains("/resume")
    {
        unlocked_local_tools.insert("archive".to_string());
    }
    if lower.contains("debug")
        || lower.contains("dap")
        || lower.contains("breakpoint")
        || lower.contains("debugger")
    {
        unlocked_local_tools.insert("debug".to_string());
    }
    if lower.contains("wait")
        || lower.contains("bekle")
        || lower.contains("background")
        || lower.contains("arka plan")
    {
        unlocked_local_tools.insert("wait".to_string());
    }
    if lower.contains("context notes")
        || lower.contains("bağlam not")
        || lower.contains("notlar")
        || lower.contains("new context")
        || lower.contains("yeni bağlam")
    {
        unlocked_local_tools.insert("context_notes".to_string());
        unlocked_local_tools.insert("new_context".to_string());
    }
    if lower.contains("memory")
        || lower.contains("hafıza")
        || lower.contains("hatırla")
        || lower.contains("recall")
        || lower.contains("remember")
        || lower.contains("öğren")
        || lower.contains("learn")
    {
        for name in ["retain", "recall", "reflect", "memory_edit", "learn"] {
            unlocked_local_tools.insert(name.to_string());
        }
    }
    if lower.contains("skill") || lower.contains("yetenek") {
        unlocked_local_tools.insert("manage_skill".to_string());
    }
    if lower.contains("security")
        || lower.contains("güvenlik")
        || lower.contains("secret")
        || lower.contains("sır")
        || lower.contains("scan")
    {
        unlocked_local_tools.insert("security_scan".to_string());
    }
    if lower.contains("video") || lower.contains("film") || lower.contains("klip") {
        unlocked_local_tools.insert("video_read".to_string());
    }
    if lower.contains("github")
        || lower.contains("pull request")
        || lower.contains(" pr ")
        || lower.contains("issue")
        || lower.contains("gh ")
    {
        unlocked_local_tools.insert("github".to_string());
    }
    if lower.contains("gitlab")
        || lower.contains("merge request")
        || lower.contains(" mr ")
        || lower.contains("glab")
    {
        unlocked_local_tools.insert("gitlab".to_string());
    }
    if lower.contains("goal") || lower.contains("hedef") {
        unlocked_local_tools.insert("goal".to_string());
    }
    if lower.contains("commit") {
        unlocked_local_tools.insert("commit".to_string());
    }

    if let Value::Array(items) = base {
        let filtered: Vec<Value> = items
            .into_iter()
            .filter_map(|item| {
                let name = item
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    .unwrap_or("");
                let keep = match name {
                    "read" | "edit" | "write" | "bash" | "search" | "glob" | "find" | "lsp"
                    | "web" | "memory" => true,
                    "skill"
                    | "subagent"
                    | "ast_grep"
                    | "ast_edit"
                    | "eval"
                    | "browser"
                    | "archive"
                    | "debug"
                    | "context_notes"
                    | "new_context"
                    | "wait"
                    | "manage_skill"
                    | "retain"
                    | "recall"
                    | "reflect"
                    | "memory_edit"
                    | "learn"
                    | "think"
                    | "goal"
                    | "commit"
                    | "security_scan"
                    | "video_read"
                    | "github"
                    | "gitlab" => unlocked_local_tools.contains(name),
                    "ask" => false,
                    other if other.starts_with("mcp__") => unlocked_local_tools.contains("mcp__"),
                    _ => true,
                };
                if !keep {
                    return None;
                }
                if name == "edit" {
                    // Expose anchor-based single edit AND atomic multi-hunk `edits` array
                    // (without error-prone 1-based line ranges) so local models can update
                    // multiple spots in one turn instead of burning 3+ round-trips.
                    return Some(json!({
                        "type": "function",
                        "function": {
                            "name": "edit",
                            "description": "Replace exact `old_text` with `new_text` in `path`, or apply multiple hunks atomically via `edits: [{old_text, new_text}]`. Include 2-4 unchanged surrounding lines in each `old_text` so the match is unique. Never include line-number prefixes.",
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string", "description": "File to edit (`<host>:/path` for a remote host)" },
                                    "old_text": { "type": "string", "description": "Exact existing snippet to replace (single-hunk mode)" },
                                    "new_text": { "type": "string", "description": "Replacement snippet (single-hunk mode)" },
                                    "edits": {
                                        "type": "array",
                                        "description": "Atomic multi-hunk edits applied in order (preferred when changing 2+ spots in the same file)",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "old_text": { "type": "string" },
                                                "new_text": { "type": "string" }
                                            },
                                            "required": ["old_text", "new_text"]
                                        }
                                    }
                                },
                                "required": ["path"]
                            }
                        }
                    }));
                }
                Some(item)
            })
            .collect();
        Value::Array(filtered)
    } else {
        base
    }
}

pub(crate) fn build_tool_definitions_for_phase(phase: crate::spavn_engine::AgentPhase) -> Value {
    let all = tool_definitions();
    if phase == crate::spavn_engine::AgentPhase::Code {
        return all;
    }
    if let Value::Array(items) = all {
        let filtered: Vec<Value> = items
            .into_iter()
            .filter(|item| {
                let name = item
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    .unwrap_or("");
                if matches!(name, "edit" | "write" | "bash") {
                    return false;
                }
                if let Some(mcp) = discover_configured_mcp_tools()
                    .iter()
                    .find(|t| t.qualified_name == name)
                {
                    return !mcp.mutating;
                }
                true
            })
            .collect();
        Value::Array(filtered)
    } else {
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spavn_engine::AgentPhase;

    #[test]
    fn local_tool_schema_is_monotonic_for_kv_prefix_cache() {
        let mut unlocked = std::collections::BTreeSet::new();
        let turn1 = tool_definitions_for_turn_with_session(
            AgentPhase::Code,
            true,
            "take a screenshot of localhost:3000",
            &mut unlocked,
        );
        let turn2 = tool_definitions_for_turn_with_session(
            AgentPhase::Code,
            true,
            "now fix the button color",
            &mut unlocked,
        );
        assert_eq!(
            turn1, turn2,
            "subsequent turn must keep identical tools array to preserve KV prefix cache"
        );
        let names: Vec<&str> = turn2
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.get("function")?.get("name")?.as_str())
            .collect();
        assert!(names.contains(&"find"), "core find must be present");
        assert!(names.contains(&"lsp"), "core lsp must be present");
        assert!(
            names.contains(&"browser"),
            "unlocked browser must stay sticky"
        );
    }

    #[test]
    fn local_edit_schema_supports_atomic_multi_edit_without_line_ranges() {
        let mut unlocked = std::collections::BTreeSet::new();
        let defs = tool_definitions_for_turn_with_session(
            AgentPhase::Code,
            true,
            "fix bug",
            &mut unlocked,
        );
        let edit = defs
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["function"]["name"] == "edit")
            .expect("edit tool present");
        let props = edit["function"]["parameters"]["properties"]
            .as_object()
            .unwrap();
        assert!(
            props.contains_key("edits"),
            "multi-hunk edits array missing"
        );
        assert!(props.contains_key("old_text"));
        assert!(props.contains_key("new_text"));
        assert!(!props.contains_key("start_line"));
        assert!(!props.contains_key("end_line"));
    }

    #[test]
    fn local_browser_unlocks_structurally_for_web_workspaces_without_keywords() {
        let base = std::env::temp_dir().join(format!("spavn-web-detect-{}", std::process::id()));
        let web_dir = base.join("web");
        let rust_dir = base.join("rust");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(web_dir.join("static")).unwrap();
        std::fs::write(web_dir.join("static/index.html"), "<html></html>").unwrap();
        std::fs::create_dir_all(rust_dir.join("src")).unwrap();
        std::fs::write(rust_dir.join("src/main.rs"), "fn main() {}").unwrap();

        // Web workspace unlocks `browser` even on a prompt with zero UI keywords.
        let mut unlocked_web = std::collections::BTreeSet::new();
        let defs_web = tool_definitions_for_turn_with_session_in(
            AgentPhase::Code,
            true,
            "fix it",
            &mut unlocked_web,
            &web_dir,
        );
        let names_web: Vec<&str> = defs_web
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["function"]["name"].as_str())
            .collect();
        assert!(
            names_web.contains(&"browser"),
            "web workspace should unlock browser structurally"
        );

        // Pure non-web workspace keeps `browser` locked on a generic prompt.
        let mut unlocked_rust = std::collections::BTreeSet::new();
        let defs_rust = tool_definitions_for_turn_with_session_in(
            AgentPhase::Code,
            true,
            "fix it",
            &mut unlocked_rust,
            &rust_dir,
        );
        let names_rust: Vec<&str> = defs_rust
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["function"]["name"].as_str())
            .collect();
        assert!(
            !names_rust.contains(&"browser"),
            "non-web workspace must not unlock browser on generic prompt"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
