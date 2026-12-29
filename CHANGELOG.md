# Changelog

## Unreleased

- **Feature, updates point out other installs**: `spavn update` and `/update` list other `spavn` copies on `PATH` and symlinks to them in `~/bin` and `~/.local/bin`, with their versions. After `/update` or a background update, the list appears on the next start.
- **CI**: a tag without a `CHANGELOG.md` entry is not released.
- **Docs**: added the missing entries for v0.3.0 to v0.3.20, written afterwards from the commit history.

## v0.3.21 (2026-12-29) — Crash-Safe Rewind, No More Pipe Hangs, Releases Gated on CI

- **Fix, `rewind` could destroy the workspace**: files were deleted before the archive was known to be readable, and a failed safety checkpoint was ignored. The snapshot is now unpacked to staging and swapped in by rename with rollback, and a failed safety checkpoint aborts the rewind.
- **Fix, checkpoints on macOS and Windows silently skipped nested directories**: bsdtar applied the top-level `.git`, `.spavn`, `target` and `node_modules` exclusions at every depth, so `src/target` or a vendored repository's `.git` was missing from the archive and deleted by `rewind`.
- **Fix, projects with the same directory name shared checkpoints**: storage is keyed by full path. Old archives are listed and restorable as `legacy:<id>`.
- **Fix, `latest` picked by name**: it is now the newest user checkpoint, never a `pre-rewind-*` one. `delete` requires an exact id and `create` never replaces an existing one. Home and its parents are refused.
- **Fix, files written during a rewind could be overwritten**: the swap stops instead. A rewind that was killed is undone or completed by the next `checkpoint` or `rewind`, and only one of them can run in a workspace at a time.
- **Change, `rewind` keeps more**: nested repositories keep their current `.git`, and the replaced files stay in `.spavn/rewind-previous` until the next rewind or `checkpoint` op `clean`.
- **Fix, `rewind` dropped group-write permissions**: the restore now keeps file modes instead of applying the umask.
- **Fix, a hook, check or `bash` command that left a background process running hung forever**: output is returned one second after the command itself exits.
- **Fix, commands could hang on a pipe held by a background process**: long-lived children (extensions, MCP, LSP, DAP, kernels, browser, background jobs) no longer inherit unrelated descriptors.
- **Performance**: checkpoints use the fastest gzip level, less than half the time for an archive about 10% larger.
- **Performance**: model requests share one HTTP agent and drain the stream tail, so consecutive calls reuse the TCP/TLS connection.
- **CI**: the release workflow runs the full CI matrix before building.

## v0.3.20 (2026-12-24) — Scroll No Longer Types Into Question Prompts

- **Fix**: scrolling no longer types `^[[A` into fullscreen question prompts.

## v0.3.19 (2026-12-24) — No API Key Gate for Private-Network Proxies

- **Fix**: the first-run API key prompt is skipped for proxies on a private network.
- **CI**: the Apple Silicon build uses `macos-latest` to avoid runner queue timeouts.

## v0.3.18 (2026-12-23) — Windows Parity and AppContainer Sandbox

- **Feature**: `--sandbox` works on Windows through a native AppContainer.
- **Fix, Windows**: path, guard, MCP, hook, LSP, vision and search behavior matches the other platforms.
- **Change, Windows**: Python children run in UTF-8, and leftover `.old` binaries are removed.
- **CI**: the test suite also runs on Windows.

## v0.3.17 (2026-12-23) — Native `/update` on Windows

- **Feature**: `/update` installs the `.zip` release on Windows, verifies its SHA-256 and swaps the running `.exe`.

## v0.3.16 (2026-12-23) — Dark Surface Contours and `/name`

- **Feature**: `/name` command.
- **Change**: sharper dark surface contours, and a rail and divider for user messages.

## v0.3.15 (2026-12-23) — Windows Terminal Support and Multi-Screen Selection

- **Windows**: TrueColor detection, correct `PATH` separators, no extra console windows, and child process trees are terminated.
- **Feature**: 256-color palettes for all themes; `/theme` is saved in `config.json`.
- **Feature**: drag selection in fullscreen continues across screens with edge autoscroll.
- **Fix**: question and extension prompts no longer corrupt the composer.
- **Harness**: the loop guard resets after edits or new output, the cloud investigation limit is 64, and empty `bash` calls are rejected.

## v0.3.14 (2026-12-22) — One Markdown Render Path, Hardened TUI

- **Change**: streaming and committed messages share one markdown renderer, so they no longer look different.
- **Feature**: mouse selection in fullscreen, an overlay sidebar on narrow screens, and an `$EDITOR` composer (`Ctrl+G` or `/editor`).
- **Fix**: trailing internal tag blocks no longer wipe the user text before them.
- **Fix**: mouse and scroll escape sequences no longer leak into the input, and a stray escape byte no longer swallows typing.
- **Fix**: Kitty inline images render instead of leaving a blank gap.
- **Security**: `remove_custom_skill` blocks path traversal.
- **Change**: `~/.spavn/skills` takes priority over `~/.claude/skills`.
- **Performance**: decoded images and inline image rows are cached, and duplicate skill scans are skipped.

## v0.3.13 (2026-12-18) — Fullscreen Mouse Toggle

- **Feature**: `/tui mouse on|off`.
- **Fix**: the rightmost scrollbar column is erased correctly.

## v0.3.12 (2026-12-18) — Hand Pointer on Links

- **Feature**: the pointer changes to a hand over links.
- **Change**: links are rendered as markdown instead of code blocks.

## v0.3.11 (2026-12-18) — Link Opens No Longer Swallowed

- **Fix**: orphaned headless Chrome processes no longer swallow link opens, and opener processes are reaped.
- **Fix**: plain-text code blocks emit real OSC 8 links, and `://` is no longer highlighted as a comment.

## v0.3.10 (2026-12-18) — Clickable URLs in Code Blocks

- **Fix**: URLs inside code blocks, including ones wrapped over several rows, open with a single click.

## v0.3.9 (2026-12-18) — Mouse Escape Leaks and URL Opening

- **Fix**: split mouse escape sequences no longer leak into the input.
- **Fix**: URLs containing `&` and `%` open correctly in the browser.

## v0.3.8 (2026-12-18) — Terminal Hardening

- **Feature**: Shift+Enter, single-click links, a draggable scrollbar, and inline images in Ghostty and Kitty.
- **Feature**: `tuiMode` setting.
- **Fix**: `Ctrl+K` no longer spins at 100% CPU.
- **Fix**: the scroll position is kept while a reply streams.
- **Fix**: safer behavior in tmux, Terminal.app and with `NO_COLOR`; a panic leaves the alternate screen cleanly.
- **Change**: `Ctrl+B` works during streaming, and the sidebar appears from 78 columns.

## v0.3.7 (2026-12-17) — Queue Preview in Fullscreen

- **Feature**: fullscreen queue preview and a live `/queue` modal.
- **Fix**: stdout output no longer leaks into the alternate screen.

## v0.3.6 (2026-12-17) — Background Auto-Update

- **Feature**: new releases are installed in the background, with a live indicator in the welcome banner.
- **Feature**: `/update` works in fullscreen.

## v0.3.5 (2026-12-17) — Fullscreen TUI

- **Feature**: fullscreen TrueColor interface with a top bar, floating composer, status footer and collapsible sidebar (`Ctrl+B`).
- **Feature**: centered approval, `/model` and `/resume` dialogs, and a command palette (`Ctrl+K`).
- **Feature**: six themes (`/theme`), responsive tables and inline image previews.

## v0.3.4 (2026-12-17) — Proportional Compaction and Visual Verification

- **Change**: compaction is proportional to the context window.
- **Feature**: visual verification gate.
- **Change**: roles are only used when chosen explicitly; they are no longer guessed.
- **Change**: deleting a single temporary file without globs or recursion is allowed in AUTO mode.
- **Feature**: a hint when a pipe hides a command's exit status.

## v0.3.3 (2026-12-16) — Local Batching and Gate Fixes

- **Change**: local models can batch up to 8 tool calls, and prompts ask for single-pass edits.
- **Fix**: tamper and unittest verification gate fixes.

## v0.3.2 (2026-12-16) — Fewer Redundant Checks

- **Performance**: `.spavn/checks/*` do not run again unless a file changed since the last pass, and are skipped for documentation-only edits.

## v0.3.1 (2026-12-16) — Fewer Verification False Positives

- **Fix**: changed assertions are not flagged as tampering when the prompt targets tests and production code changed too.
- **Fix**: temporary, backup and log files no longer trigger verification nudges.
- **Change**: compaction triggers on the token budget only.
- **Change**: shell children run with non-interactive defaults, and silent timeouts include a hint.

## v0.3.0 (2026-12-16) — Layered Harness, New Tools and Containment

- **Feature**: new tools, including `todo`, `wait`, `goal`, `context_notes`, `commit`, `ast_edit`, `github`, `gitlab`, `security_scan`, `video_read` and the memory and skill tools.
- **Feature**: secrets vault (`/secrets`) with output redaction, and internal URLs such as `git://`, `pr://` and `session://`.
- **Feature**: workspace helpers in `eval`, JSON Schema results for subagents, and tabs, console and network access in `browser`.
- **Feature**: desktop control on macOS, Windows and Linux X11.
- **Security**: relative writes and shell paths cannot leave the workspace through a symlink or `..`.
- **Security**: a denied action cannot be retried through another command form, and removal claims are verified.
- **Change**: a tool-call loop guard and a hard investigation budget stop unproductive turns.

## v0.2.50 (2026-12-14) — No Context Windows Guessed From Model Names

### Context Window (`src/router/mod.rs`, `src/router/openai.rs`)
- **Fix, context windows were guessed from model names**: when no source reported a window, SPAVN matched substrings of the model id against a hardcoded table (`gemini` → 1 M, `gpt-5.4` → 272 K, `grok-4` → 256 K, `32k` in a local id → 32 K, Ollama → 32 K, …), which silently went stale as models changed. The table is removed: the window comes only from Ollama's live `/api/ps`, the server's `/v1/models`, the provider catalog or `config.json`. A model none of them describes gets one fixed 128 K working assumption; pin a different value with the provider's `context_window`.
- **Fix, Ollama was forced to a guessed `num_ctx`**: `num_ctx` is now sent only when the window is known, so Ollama keeps its own default instead of allocating a guessed KV cache.

## v0.2.49 (2026-12-14) — Local Models Use Their Full Context Window

### Context Window (`src/router/mod.rs`, `src/config.rs`, `src/turn/mod.rs`)
- **Fix, local models were capped at 64 K regardless of what they serve**: v0.2.45 added a hardcoded `localPromptBudget` default of 65 536 tokens, so `qwen4-heretic` showed `3.1k / 64k` and compacted at 64 K although the server advertises 262 144. The cap and the `localPromptBudget` setting are removed; a local model now uses the window its server reports in `/v1/models`, exactly like a cloud model.

## v0.2.48 (2026-12-14) — Local Network Hint Points at the Terminal

### macOS Local Network (`src/router/mod.rs`)
- **Fix, the `No route to host` hint sent users to the wrong place**: v0.2.47 told users to enable spavn itself in the Local Network list. A command-line tool runs under its terminal's grant, and the usual cause is a terminal that was updated while its sessions stayed open (iTerm keeps them in a long-lived `iTermServer`), which loses the grant until the terminal is fully quit. The hint now says to check the terminal app's Local Network switch and, if it is already on, to quit the terminal with Cmd+Q and reopen it.
- **Correction to v0.2.47**: its release notes credited the stable signing identifier with fixing lost LAN access. The observed cause was the stale terminal session described above; the v0.2.47 entry below is restated accordingly, and the identifier stays as a consistent code identity, not as the fix.

## v0.2.47 (2026-12-14) — Stable macOS Signing Identity, Truthful Failover Footer

### macOS Signing (`src/slash_commands/mod.rs`, `install.sh`, release workflow)
- **Change, one code identity across updates**: the installer and the self-update/`/reload` path ad-hoc signed the binary without an identifier, so macOS named it after the staging file (`.spavn.tmp.<pid>`). Every install path (release archives, `install.sh`, self-update, `/reload`) now signs as `dev.spavn.cli`.
- **Fix, `No route to host` explains itself**: a `.local` or private-address endpoint that fails this way prints a macOS Local Network hint (text corrected in v0.2.48).

### Model Attribution (`src/turn/mod.rs`)
- **Fix, a cloud failover answer was labelled as the local model**: after a local model failed over to `fallback_cloud_model`, the footer still showed the local key (`✓ qwen4-heretic`) for the cloud answer. The footer, the tool audit and `session-X.models` now name the model that actually answered.

## v0.2.46 (2026-12-14) — Gate Auto-Run No Longer Scans the Disk

### Verification Gate (`src/harness.rs`, `src/harness/worktree.rs`, `src/turn/mod.rs`)
- **Critical, `AUTO TEST RUN` hung for up to 15 minutes in a session started from `~`**: suite detection walked up from an edited file to the home directory or `/`, where stray `*_test.py` files made it a "Python project", so the gate demanded and then ran `python3 -m pytest` (or `cd / && python3 -m pytest`) over the whole disk. An edit to `/tmp/x.sh` was enough. The filesystem root, the home directory and its ancestors, and the temp roots are no longer treated as projects.
- **Fix, unrelated files counted as edits outside git**: in a non-git home, temp or root workspace the mtime scan picked up files written by other processes (`~/.zsh_history`), which then demanded a suite. Those roots now report no turn changes.
- **Fix, the auto-run looked frozen**: SPAVN's own suite run now shows the same live spinner as model tool calls ("Test suite running").

## v0.2.45 (2026-12-13) — Verification Gate, Local-Model Budget, Research Role

### Verification Gate (`src/harness.rs`, evals)
- **Feature, a turn that touched code is not done until the project's suite is green**: language-agnostic suite detection (go/rust/js/deno/python/swift/elixir/jvm/ruby/dart/php/dotnet/make), `.spavn/test-command` + `SPAVN_TEST_CMD` override, baseline and auto-run, up to two nudges naming the exact command. Smoke/runtime output no longer satisfies the gate when a suite exists.
- **Fix, cheat paths closed**: edits made through the shell, weakened/deleted tests, piped or backgrounded "fake pass" commands and runaway tool arguments no longer count as verification.
- **Measured**: 6 hard eval tasks with local M3 models — `kat-coder` 6/6, `ornith` 6/6, 0 tampered runs; 8 of 12 runs needed a gate nudge to reach green.

### Local Models (`src/router/*.rs`, `src/turn/*.rs`)
- **Feature, `localPromptBudget`**: a local engine's advertised window says nothing about prefill speed or free RAM, so local turns are compacted against a 64 K default budget while the HUD keeps the raw window.
- **Fix, context window discovery**: reads llama-swap's nested `meta.n_ctx` / `meta.llamaswap.n_ctx`, so a 262 K engine is no longer treated as 128 K before its first load.
- **Fix, a dropped stream keeps its partial answer** and an empty truncated stream reports an actionable error instead of silence.
- **Feature, `digestModel`** (`src/tools/digest.rs`, off by default): pages ≥ 24 K chars fetched by `web`/`read` are summarized against the current request by a fast model; any failure keeps the raw page. Local models with ≥ 128 K windows get up to `window / 8` chars of a page instead of 10 K.

### Sessions & Audit (`src/session.rs`, `src/spavn_engine.rs`, `src/main.rs`)
- **Feature, `research` role** (`/role research`, also `araştır`): answers only from evidence retrieved in the turn, with source URLs and dates.
- **Fix, compaction lost the agent's own history**: the full session is archived to `session-X.pre-compact-<n>.jsonl.bak` first, and state-changing tool calls survive repeated compactions.
- **Feature, `session-X.models`**: every model switch in a session is recorded; tools audit under the model that actually issued the call.
- **Fix, shell mutations were unaudited**: `rm`, redirects and `ssh … python3 -` rewrites are now recorded in the audit trail.
- **Feature, panic log**: panics are appended to `~/.spavn/logs/panic.log` so a session that dies in a detached tab leaves a trace (MSRV raised to 1.81 for `PanicHookInfo`).

### Test Suite Isolation
- **Fix, three tests failed only in the full parallel suite**: `SPAVN_HOME` is process-global, so edit/shell tests on other threads wrote audit records and background-job logs into another test's temporary root. Audit writes in tests are now opt-in per thread (`AUDIT_CAPTURE`), and the background-job tests hold the env lock. `suite_detection_covers_every_supported_ecosystem` expected bare `unittest` on hosts without pytest, although its fixture keeps tests only under `tests/` (correctly detected as `unittest discover -s tests`); it passed only where pytest is installed. `cargo test --all-targets --all-features`: 564 tests green in 9 consecutive full runs on macOS and on Linux without pytest; `clippy -D warnings` and `fmt --check` clean.

## v0.2.44 (2026-12-11) — Installer Contract + Remote Search Fidelity

### Remote `search`/`glob` (`src/tools/search.rs`)
- **Critical, a failed remote search still read as `(no matches)`**: the server-side cap is `rg … | head -n 80`, and a pipeline reports `head`'s status, so `rg`'s exit 2 (missing path, unreadable tree, bad regex) arrived as exit 0 with empty stdout. The parked-status wrapper (`capped_remote_pipe`) now records the real status in a temp file on the left side of the pipe and re-emits it as the shell exit code, so `Remote search failed (ssh <host>, exit 2): <stderr>` finally reaches the model. Live-verified: a nonexistent remote path reports `rg: … No such file or directory` instead of "no matches".
- **Fix, remote `glob` leaked `.git` internals**: `rg --files -g '**/*'` *overrides* the gitignore and hidden filters, so a glob over a project root returned `.git/objects/**`, `node_modules`, `target`. The remote branch now mirrors the local one: brace-expanded positives first, then `-g '!**/.*'` (unless `hidden`), then the shared `RG_IGNORE_GLOBS` negations. Measured on `litellm-go`: 38 noisy paths → 7 real files.
- **Fix, remote `search` ignored the shared denylist**: it descended `node_modules`/`target`/`.git` even though the local branch excludes them. Both remote branches now share `remote_ignore_glob_args()`.
- **Fix, `--max-columns-preview` was unconditional**: ripgrep < 12 rejects the flag with exit 2 and *no output*, so every `search` on an older distro package looked like a miss. The local branch probes `rg --help` once per process (`rg_supports_max_columns_preview`, `OnceLock`), the remote branch probes on the host, and a build without the flag simply runs without it.

### Installer Contract (`install.sh`, `src/update.rs`)
- **Test, the inode rule is now locked**: `install_script_stages_a_fresh_inode_instead_of_copying_in_place` fails if `install.sh` ever stops staging (`.spavn.tmp.*` + `mv -f`) or starts `cp`-ing onto `$INSTALL_DIR/spavn`, and requires the `--version` probe. `cp` over a live binary leaves a stale code signature on that inode and the next `execve()` is SIGKILLed (137) with no output.
- **Docs (`README.md`)**: the "From source" recipe ends with `./install.sh --local`, and Troubleshooting explains the `[1] killed` (137) symptom instead of leaving it to guesswork.

### Test Suite Isolation (`src/test_support.rs`, `src/session.rs`, `src/memory.rs`, `src/tools/eval.rs`)
- **Fix, a flaky prompt test exposed a real race**: `session` tests swapped the process-global `SPAVN_HOME` under a module-local lock while `memory::tests::cached_prompt_is_byte_identical_until_invalidated` read the same variable through `spavn_dir()`. The prompt lost `~/.spavn/PROFILE.md` mid-assertion and the suite failed depending on timing. A crate-wide `ENV_LOCK` now serializes every env mutation (`with_spavn_home`, `with_var`, restoring on unwind) against every env-dependent assertion.

### Tests
- New: `capped_remote_pipe_keeps_the_exit_status_and_the_cap`, `remote_search_command_guards_the_preview_flag`, `local_preview_probe_matches_the_installed_rg`, `remote_glob_excludes_vcs_and_build_trees`, `install_script_stages_a_fresh_inode_instead_of_copying_in_place`, `with_var_restores_the_previous_value_after_a_panic`, `with_spavn_home_points_the_root_at_the_given_directory`; the live `remote_live_search_and_glob` now also asserts that a broken remote path is reported as a failure.
- `cargo test` 451 lib + 30 integration/bin tests green (repeated 3× for the race), `cargo clippy --all-targets -- -D warnings` clean, `cargo fmt --check` clean, live `search`/`glob` re-verified against `noospire-server` (rg 15.2.0).

## v0.2.43 (2026-12-11) — Context Flood Hardening (remote search/glob/read, subagent, tail)

### Context Safety (`src/tools/search.rs`, `src/tools/read.rs`, `src/tools/subagent.rs`, `src/spill.rs`)
- **Critical, remote `search`/`glob` were unbounded (`src/tools/search.rs`)**: both branches used `Command::output()`, which waits without a deadline and buffers the whole stream before any clamp. `ConnectTimeout` only covers the TCP handshake, so a slow remote `rg` could hang the turn indefinitely, and the raw stream reached the model untouched. They now run through `run_command_with_timeout` (20 s hard deadline, 4 MiB capture cap, process-group kill) via one shared `ssh_run` helper. Measured on a 73 GB home tree: **246,753 B / 2.01 s → 10,048 B / 0.19 s**.
- **Fix, silent remote failures (`remote_search_result`)**: empty stdout used to mean `(no matches)` even when `ssh` exited 255. Exit 1 is now a miss, anything else surfaces `Remote search failed (ssh <host>, exit <code>): <stderr>`, and a timeout with partial output keeps the matches plus a notice.
- **Fix, remote `read` streamed whole files (`src/tools/read.rs`)**: `cat` pulled the entire file into memory before any line window applied, so `read host:/var/log/big.log:1-20` paid for the whole log. It is now `head -c 4 MiB` (plus `ls` for directories) under the same 20 s deadline.
- **Fix, server-side cap for remote `rg`**: the `grep` fallback already ended with `| head -n 80`; the `rg` branch did not, so megabytes still crossed the wire before the client-side clamp. Both branches now cap at `SEARCH_MAX_LINES`.
- **Fix, `--max-columns` destroyed the match (`--max-columns-preview`)**: a long matching line was replaced by `[Omitted long matching line]`, hiding the evidence with no byte saving. `--max-columns-preview` keeps the prefix at the same cost, and the local branch now uses the `SEARCH_MAX_COLUMNS` constant instead of a literal.
- **Fix, sub-agent transcripts were never clamped (`src/tools/subagent.rs`)**: a scout/worker tool result entered the message list with no compaction or shaking above it, so one oversized result was re-sent on every remaining step. Results now pass through `clamp_tool_result`.
- **Refactor, one truncation implementation (`src/spill.rs`, `src/tools/shell.rs`)**: `bash` carried its own 12 KB head/tail splice while the turn loop used a 48 KB one, leaving every 12–48 KB result unguarded in between. Both now share `clamp_with_budget` / `ClampBudget` (`BASH_RESULT_BUDGET` 12 KB, `TOOL_RESULT_BUDGET` 48 KB), and both compaction passes share `shake_tool_text`.

### Compaction (`src/harness.rs`, `src/session.rs`, `src/turn/context.rs`)
- **Critical, mid-turn token overflow never compacted (`src/harness.rs`)**: `should_full_compact` AND-ed the token threshold with `message_count > MESSAGE_COUNT_HARD_LIMIT`. A single tool result can exceed the window while only six messages exist (the 18 MB remote search that pushed a 1M-token session to 4.5M), so the gate never fired again. Mid-turn now triggers on the token threshold alone; the turn-start path keeps its message-count requirement.
- **Fix, the compaction tail was untouchable (`src/session.rs`, `src/turn/context.rs`)**: the last four messages were preserved verbatim regardless of size, and shaking skipped everything at/after the active user message. An 18 MB result arriving mid-turn therefore survived every guard. Tail results above 32 KB (`TAIL_TOOL_MAX_BYTES`) are now shaken, while the two newest results always stay intact.

### Providers (`src/router/mod.rs`)
- **Fix, unreadable `config.json` wiped the model cache**: `load_user_config` falls back to a default with no providers on a parse error, and pruning against that empty set deleted every cached model row plus `last_model`. Pruning is now a no-op when the live provider set is empty (`pruning_is_safe`).

### Tests
- New: `remote_search_result_separates_a_miss_from_a_failure`, `mid_turn_token_overflow_compacts_even_with_few_messages`, `compaction_shakes_oversized_tail_results_but_keeps_the_newest`, `mid_turn_oversize_results_are_shaken_but_the_newest_two_stay`, `bash_budget_is_tighter_than_the_generic_tool_budget`, `shake_tool_text_is_bounded_and_keeps_the_recovery_marker`, `pruning_never_runs_against_an_unreadable_config`.
- `cargo test` 443 lib + 30 integration/bin tests green, `cargo clippy -- -D warnings` clean, `cargo fmt --check` clean, live remote `search`/`glob` re-verified against `noospire-server`.

## v0.2.42 (2026-12-11) — Configurable Agent Name (`agentName`)

### Identity (`src/config.rs`, `src/memory.rs`, `src/hud/menus.rs`)
- **Feature, `agentName` config key**: The agent's self-name is now user configuration, not a hardcode. `{"agentName": "Neo"}` in `~/.spavn/config.json` makes the `# Identity & Role` line and the command-menu title read `Neo`; unset keeps the built-in `SPAVN` name, so nothing changes for existing installs. `agent_name` works as an alias and an unset value is never written back to the file.
- **Hardening, name sanitisation (`sanitize_agent_name`)**: Control characters and newlines collapse to spaces (a crafted name cannot forge an extra prompt section), the value is trimmed, and it is capped at 32 characters on character boundaries so an overlong value cannot bloat every system prompt.
- **Caching, prompt key (`PromptCacheEntry`)**: The resolved name is part of the system-prompt cache key, so editing `agentName` takes effect on the next turn instead of after a restart.
- **HUD (`src/hud/menus.rs`)**: The command-menu header now renders the configured name and the real crate version instead of a hardcoded `SPAVN v0.1` string.

### Tests
- **`tests/agent_name.rs` (new)**: Six integration tests against a scratch `SPAVN_HOME` covering the unset default, the configured name reaching the prompt, live edits to `config.json`, prompt-injection attempts via newlines, the 32-character cap, and blank values. Unit tests cover the sanitiser boundaries (empty, whitespace, control characters, exact cap, truncation without trailing space, non-ASCII) plus serde round-trip and alias handling.
- Fixed a `needless_borrow` clippy error in `src/harness.rs` that blocked `clippy -D warnings`.

## v0.2.41 (2026-12-09) — Per-Ecosystem Denylist Verification Harness

### Verification Harness (`src/harness.rs`)
- **Refactor, per-ecosystem denylist normalization (`TestEcosystem`)**: Replaced the brittle global allowlist of non-narrowing test flags with an isolated per-ecosystem denylist across 10 languages (Rust, Go, Python, JS/TS, Swift, CTest, Elixir, JVM, Ruby, .NET). Only narrowing flags (`-run`, `-skip`, `-short`, `-tags`, `-p`/`--package`, `--doc`, `--ignored`, `-k`, `-m`, `-t`/`--grep`, `--filter`, etc.) and positional targets are preserved; all other current or future flags (`-race`, `-count=1`, `-v`, `-trimpath`, `--timings`, `--strict-markers`) are dropped automatically so full-suite runs cleanly clear prior failures without flag collisions (e.g. Go `-p` parallelism vs Rust `-p` `--package`).
- **Package & file scope subsumption**: Unfiltered package/file runs now clear narrower failures in the same scope (`go test .` clears `go test -run ... .` without clearing `./...`; `pytest tests/a.py` clears `tests/a.py::test_x`; `rspec`/`mix test` file runs clear `:line` failures; Rust `--package=X` normalizes to `-p X`).

## v0.2.40 (2026-12-09) — Remote Host Runs over MCP

### Orchestration
- **Observability, headless progress & MCP heartbeat (`src/turn/mod.rs`, `src/mcp_server.rs`)**: Headless (`-q -j`) runs now emit single-line `[spavn:progress]` events on `stderr` at each LLM step, tool call and recovery without touching `stdout` JSON. `spavn mcp` streams those lines as MCP `notifications/progress` (when `progressToken` is provided) and emits a 30s heartbeat on silence so long runs stay observable.
- **Ergonomics, large-file `write` & empty-stop recovery (`src/tools/schema.rs`, `src/turn/mod.rs`)**: Guided `write` toward modular files (~500 lines) and upgraded empty-stop recovery after long reasoning bursts (`>= 2000` chars) to suggest splitting large monoliths or expanding incrementally with `edit`.
- **Reliability, default `go test -timeout` guard (`src/tools/shell.rs`)**: `bash` now injects `-timeout <N>s` (capped below the outer shell timeout) into `go test` invocations that omit `-timeout`, ensuring deadlocked tests print goroutine stack dumps instead of hanging silently for Go's 10-minute default.
- **Feature, `spavn_run` `host` (`src/mcp_server.rs`)**: One MCP server can now drive spavn on other machines. With `host` (an SSH alias such as `m2`), the run executes there via `ssh -o BatchMode=yes`, inside the repo on that host, so code never leaves it. `cwd` may use `~/`, `remote_bin` overrides the remote binary path. Hosts are validated (no option or shell injection) and every argument is single-quoted for the remote shell.
- **Fix, `files_changed` on macOS (`src/main.rs`)**: Worktree paths were reported as absolute `/private/var/...` paths because macOS resolves `/var` through a symlink; they are now repo-relative as intended.
- **Remote fallbacks match rg more closely (`src/tools/search.rs`)**: the `find` fallback of `glob` now skips `.git`, `node_modules`, `target`, `dist` and dot-paths (unless `hidden`), and the `grep` fallback of `search` now honours `context` (`-C`) and the file glob (`--include`) and skips dot-directories like rg.
- **Fix, remote `search`/`glob` fallbacks (`src/tools/search.rs`)**: On hosts where `rg` is not on the SSH PATH, `search` fell back to basic `grep`, so alternations like `a|b` matched nothing; it now uses `grep -E`. `glob` fell back to `find -name`, which never matches patterns with `/` such as `**/*`; recursive globs are now translated (`**/x` → `-name x`, paths → `-path`). The remote PATH also includes `~/.local/bin` and `~/.cargo/bin`.

## v0.2.39 (2026-12-09) — Edit Data-Loss Fix & Resilient Escalation

### Fixes
- **Critical, `edit` (`src/tools/edit/mod.rs`)**: An edit call that omitted `new_text` was treated as an empty replacement, silently deleting the matched code while reporting success. A missing field is now rejected with `MISSING_NEW_TEXT` and the file is left untouched; an explicit `""` still deletes on purpose. Applies to single and multi-edit forms.
- **MCP server (`src/mcp_server.rs`)**: A running `spavn mcp` server broke after the binary was upgraded in place (Linux reports the old path as `(deleted)`, so every `spavn_run` failed with `No such file or directory`). It now runs the binary installed at the same path.
- **Escalation (`src/turn/mod.rs`)**: When a stuck local loop escalated to `fallback_cloud_model` and that model failed (404, missing key, no credits), the whole run aborted. The step now falls back to the local model and the task continues.

## v0.2.38 (2026-12-09) — MCP Server Mode & Isolated Worktree Runs

### Orchestration
- **Feature, `spavn mcp` (`src/mcp_server.rs`)**: Stdio MCP server (JSON-RPC 2.0) exposing a `spavn_run` tool so orchestrators (Hermes, Claude Code, Cursor) can call spavn natively. Each call runs a process-isolated headless spavn and returns its JSON result.
- **Feature, `--worktree` / `--apply` (`src/main.rs`, `src/tools/subagent.rs`)**: Headless runs can work inside an isolated git worktree (dirty + untracked state mirrored). The JSON result includes the patch; `--apply` applies it to the repo only when the turn succeeds. The worktree is always cleaned up.
- **Feature, richer `--json` result**: Added `files_changed` (repo-relative), `cost_usd` and `worktree` fields.

## v0.2.37 (2026-12-09) — Universal Structural Harness, Security Hardening & Windows CI

### Universal Harness (`src/harness.rs`, `src/turn/mod.rs`, `src/spavn_engine.rs`, `src/tools/`)
- **Refactor, language-agnostic verification & premature-stop gates**: Replaced TR/EN word-list heuristics (`detect_success_claim`, `discloses_untested_status`, `prompt_forbids_execution`, `user_asked_report_only`, Turkish role/tool/stopword/dummy-comment lists) with deterministic structural verification and punctuation-based premature-stop gates.

### Security, Reliability & Cross-Platform (`src/hud/`, `src/http.rs`, `src/config.rs`, `src/spavn_engine.rs`, `src/tools/`)
- **Fix, browser URL opener validation (`src/hud/pickers.rs`)**: Enforced `http://`/`https://` scheme, rejected control/whitespace/shell metacharacters, and used `open --` on macOS.
- **Fix, explicit HTTP response limit (`src/http.rs`)**: Added explicit `16 MiB` limit on all `ureq` `read_to_string()` body reads.
- **Fix, atomic `0o600` secret/cache writes (`src/spavn_engine.rs`, `src/config.rs`)**: Switched `audit.key`, `models_cache.json`, and `models_dev_cache.json` to `write_atomic` to close permission TOCTOU windows.
- **Fix, SSH fleet radar hardening (`src/hud/cards.rs`)**: Added `-o BatchMode=yes`, `--` argument separator, and rejection of targets starting with `-`.
- **Fix, cross-platform utilities & zero prod `unwrap()`**: Replaced `/bin/date` fork with pure Rust `SystemTime` civil calendar conversion, `/tmp` with `std::env::temp_dir()`, `which` with `PATH` lookup, and removed the final 4 production `.unwrap()` calls in `browser.rs` and `eval.rs`.
- **Fix, Windows CI (`src/turn/mod.rs`, `src/turn/bridge.rs`)**: Gated `turn::bridge` module with `#[cfg(unix)]` so `cargo clippy --all-targets --all-features -- -D warnings` passes on Windows, Ubuntu, and macOS.

## v0.2.36 (2026-12-09) — Security Hardening, Monotonic KV-Cache Tool Schema & Warm LSP Diagnostics

### Security & Sandbox Hardening (`src/guard.rs`, `src/http.rs`, `src/update.rs`, `src/session.rs`, `src/tools/`)
- **Fix, path policy & Seatbelt SBPL hardening (`src/guard.rs`, `src/tools/shell.rs`)**: Enforced `SECRET_HOME` and `SYSTEM_WRITE_DENY` before allowlist evaluation in `PathPolicy::check`, escaped SBPL profile strings, and made the egress gate fail-closed.
- **Fix, SSRF & egress classifier gaps (`src/guard.rs`, `src/http.rs`, `src/tools/web.rs`, `src/tools/browser.rs`)**: Blocked trailing-dot FQDNs and `0.0.0.0/8`, resolved relative redirects before SSRF checks, honored `allow_local` without public-redirect bypass, added a CDP Fetch SSRF guard covering IPv4-mapped IPv6 and full IPv6 link-local (`fe80::/10`) + ULA (`fc00::/7`) ranges without false-positiving `fc*`/`fd*` public domains.
- **Fix, self-update integrity & tar-slip (`src/update.rs`)**: Made SHA-256 checksum verification fail-closed, added curl timeouts, validated tar archive entries via `tar -tvzf` to reject symlinks/hardlinks/devices/FIFOs before extraction, and enforced `0o700` binary permissions.
- **Fix, session & eval isolation (`src/session.rs`, `src/tools/eval.rs`, `src/tools/mod.rs`)**: Switched session rewrites to atomic `0o600` temp-file + rename, scrubbed sensitive host env vars from sandboxed `eval` kernels, and wired graceful tool shutdown.

### Coding Intelligence & KV-Cache Speed (`src/tools/schema.rs`, `src/tools/edit.rs`, `src/tools/lsp.rs`, `src/turn.rs`, `src/harness.rs`, `src/router/openai.rs`)
- **Perf, monotonic local tool schema (`src/tools/schema.rs`, `src/turn.rs`)**: Kept core `find`/`lsp` definitions stable in local tool schemas to preserve llama-server KV prefix cache across turn steps.
- **Feat, atomic multi-hunk `edit` & zero-cold-start warm LSP diagnostics (`src/tools/edit.rs`, `src/tools/lsp.rs`)**: Added atomic multi-hunk `edits` array support in the local edit schema, language-filtered `quick_warm_diagnostics()` with FNV-1a `content_hash` tracking and `resolved_target` paths, and graph-centrality + git-recency ranked Repo Map (`300` file scan cap).
- **Feat, adaptive cloud `reasoning_effort` & escalation (`src/router/openai.rs`, `src/turn.rs`)**: Wired adaptive reasoning effort tiering and consecutive test-failure escalation with RAII cleanup (`TurnReasoningEffortGuard`).

## v0.2.35 (2026-12-06) — Live AccessMode Sync, Tool Security Hardening & Role Dispatch

### Runtime Access & Phase Sync (`src/turn.rs`)
- **Fix, `SOVEREIGN` / `AUTO` / `SAFE` mode desync**: Injected live `AccessMode`, `AgentPhase` (`PLAN`/`CODE`), and `Active Default Host` ephemerally on every LLM turn via `inject_runtime_access_context()` so switching modes mid-session immediately updates model awareness without invalidating the KV-cache prefix.
- **Fix, sticky dock drift & Bridge role/phase delivery**: Synchronized sticky dock status on each turn step and wired `decorate_user_prompt()` into `run_bridge()` so Desktop/Bridge sessions receive active role and phase preambles.

### Tool Security Boundaries (`src/tools/`)
- **Fix, `sqlite3` dot-command RCE (`src/tools/read.rs`)**: Restricted SQLite dot-commands to `.tables`/`.schema` and added `-readonly`.
- **Fix, `rg` flag injection (`src/tools/search.rs`)**: Passed `-e <pattern> --` to `rg` so patterns starting with `--` cannot inject flags like `--pre=`.
- **Fix, `browser` `userinfo@` SSRF (`src/tools/browser.rs`)**: Stripped `userinfo@` via `authority.rsplit('@').next()` before host/IP validation.
- **Fix, sandbox & gate hardening (`src/tools/shell.rs`, `src/tools/eval.rs`, `src/tools/subagent.rs`, `src/tools/lsp.rs`, `src/tools/mod.rs`)**: Evaluated relative `check_bash_gate` paths against `ctx.last_cwd`, blocked remote SSH under `--sandbox`, honored `ctx.sandbox` in `eval` kernel spawning and `subagent` contexts, blocked `worker` subagents in `PLAN` phase, added `AUTO`-mode approval for sensitive `py`/`js` script calls, enforced `enforce_path` in `exec_lsp`, and guarded `prompt_user_approval` when `!ctx.can_prompt`.

### Role Dispatch & HUD (`src/spavn_engine.rs`, `src/main.rs`, `src/session.rs`, `src/hud/cards.rs`)
- **Fix, Turkish `İ` normalization & tie-breaking**: Normalized dotted `i\u{307}` in role dispatch, prioritized `Security`/`Reviewer` on 1–1 ties with `Coder`, aligned `AUTO` role header badges, and stripped `[ROLE:` prefixes during compaction/recap.

## v0.2.34 (2026-12-03) — Instant TUI Startup, Disk-Cached MCP Discovery & Non-Blocking Quota

### Startup Performance & MCP Discovery (`src/tools/mcp_subagent.rs`, `src/memory.rs`, `src/turn.rs`, `src/main.rs`)
- **Fix, synchronous startup stall (~1.9s → ~59ms)**: Moved MCP `initialize` + `tools/list` probing off the interactive startup path into a background warmup (`spawn_background_mcp_discovery()`) backed by a config-fingerprinted 6-hour TTL disk cache (`~/.spavn/mcp_discovery_cache.json`, stale-while-revalidate).
- **Perf, parallel HTTP MCP probe & in-flight deduplication (`src/tools/mcp_subagent.rs`)**: Replaced the one-shot `LazyLock` with a refreshable `Mutex + Condvar` cache, parallelized HTTP `initialize` and `tools/list` probes via `std::thread::scope`, avoided caching all-failed probes, and wired `/reload` to invalidate MCP, tool-schema, and system-prompt caches.
- **Fix, KV-cache-safe turn-start prompt sync (`src/memory.rs`, `src/turn.rs`)**: Startup `cached_system_prompt()` uses non-blocking cached MCP instructions; `run_agent_turn()` finalizes `messages[0]` via `cached_system_prompt_ready()` before the first API request so prompt prefixes remain byte-identical across turns.

### Non-Blocking Quota Hook (`src/hud/cards.rs`, `src/main.rs`)
- **Fix, unbounded `quota-quick.mjs` hang & 100ms startup block**: Added a 2-second hard timeout to `fetch_quick_quota_line()` and switched startup to `fetch_quick_quota_line_nonblocking()` (reads `~/.spavn/quota_quick_cache.txt` immediately and refreshes in the background).

## v0.2.33 (2026-12-03) — Terminal HUD Overhaul & Standard MCP Instructions

### Terminal UI, HUD & Markdown Fixes (`src/turn.rs`, `src/state.rs`, `src/ansi.rs`, `src/markdown.rs`, `src/hud/`)
- **Fix, `LIVE_TASKS` false-positive hijacking & raw Markdown leak (`src/turn.rs`, `src/state.rs`)**: Stopped tool-less final responses from populating the live task dock with user-facing checklists; skipped fenced code blocks, stripped inline Markdown (`**`/`__`/`` ` ``), and truncated dock entries dynamically with `…`.
- **Fix, display width, multi-line queue & Markdown tables (`src/ansi.rs`, `src/markdown.rs`, `src/hud/dock.rs`, `src/hud/pickers.rs`)**: Fixed 1-cell symbol/combining-mark width accounting, collapsed newlines in queue/steer badges, prevented inline-code `*` from opening bold/italic spans, and fixed table column alignment when trailing `|` is omitted.
- **Fix, dock shrink flicker, menu borders & clean session resets (`src/hud/dock.rs`, `src/hud/menus.rs`, `src/hud/title.rs`, `src/session_title.rs`, `src/slash_commands.rs`)**: Synchronized dock shrink redraws inside `\x1b[?2026h...\x1b[?2026l`, fixed menu/model-picker border alignment, prioritized dynamic hint badges, and added `TITLE_GEN` + `clear_window_topic()` for `/new`, `/clear`, and `/resume`.
- **Fix, cards & toolcard formatting (`src/hud/cards.rs`, `src/hud/toolcard.rs`)**: Fixed update banner width/styling, OSC1337 long-path truncation, `fleet_radar` `OFFLINE` alignment, pure-deletion diff markers, and missing `RESET` sequences.

### MCP & Cross-Platform CI (`src/tools/mcp_subagent.rs`, `src/memory.rs`)
- **New, standard MCP `InitializeResult.instructions` support**: Captures and injects MCP `2024-11-05` server-advertised `instructions` into the system prompt across both stdio and HTTP transports.
- **Fix, non-Unix CI builds**: Resolved unused `bridge_socket` / `--bridge` warnings on non-Unix targets and isolated subdir CWD read-dedup test state.

## v0.2.32 (2026-12-03) — UTF-8 Char-Boundary Safety Sweep & Vision Regression Tests

### UTF-8 & Char-Boundary Hardening (`src/router/vision.rs`, `src/tools/web_search.rs`, `src/tools/archive.rs`, `src/hud/mod.rs`, `src/spavn_engine.rs`)
- **Fix, HTML entity decoder 12-byte slice panic (`src/tools/web_search.rs`)**: Replaced raw `&tail[..tail.len().min(12)]` in `decode_entities` with ASCII byte search (`tail.as_bytes().iter().take(12).position(|&b| b == b';')`) so multi-byte characters (`—`, `İ`, etc.) crossing byte 12 after `&` never panic.
- **Fix, Unicode lowercase offset drift in `archive` search (`src/tools/archive.rs`)**: Added `find_case_insensitive_byte_pos` to map case-insensitive matches back to original `content` byte offsets instead of slicing `content` with byte positions computed on `content.to_lowercase()` (where Turkish `İ` expands from 2 to 3 bytes), and guaranteed `byte_end >= byte_start`.
- **Fix, thinking-box prefix slice & trace hash slicing (`src/hud/mod.rs`, `src/spavn_engine.rs`)**: Guarded `state.partial_line[pfx_len..]` with `starts_with(&state.partial_prefix)` and replaced raw `&r.hash[..8.min(r.hash.len())]` with `r.hash.chars().take(8).collect()`.
- **Tests, Turkish `İ` & em-dash `—` regressions (`src/router/vision.rs`, `src/tools/web_search.rs`, `src/tools/archive.rs`)**: Added regression tests covering `extract_dragged_images_raw`, `decode_entities`, and `archive` search with Turkish `İ` and `—` characters.

## v0.2.31 (2026-12-01) — Adaptive Local & Pure Context-Window Auto-Compact Thresholds

### Context Budget Calibration (`src/harness.rs`, `src/router/mod.rs`, `src/turn.rs`)
- **Fix, pure context-window compaction caps (no `flash` name penalty)**: Removed `flash` from the low-cost compaction cap so all paid cloud models (including 1M Flash models) scale purely by their actual `context_window` (`96k` shake / `240k` compact for `>=500k`; `48k` shake / `min(80%, 120k)` compact for `<500k`). Only strict `free`-tier endpoints stay capped at `32k` / `64k`.
- **Fix, window-proportional local LLM context shaking (`src/harness.rs`)**: Local models now scale turn-start Context Shaking to `55%` of their actual context window clamped to `12k..48k` (e.g. `12k` on 16k, `18k` on 32k, `36k` on 64k, `48k` on 128k) so small local models shake before hard compaction while 64k–128k M-series models retain working memory without KV-cache thrashing.

## v0.2.30 (2026-12-01) — Subagent Budget Final Synthesis & Glob `{a,b}` Brace Expansion

### Field-Tested Fixes (`src/tools/subagent.rs`, `src/tools/search.rs`)
- **Fix, subagent `max_steps` wrap-up notice + final tools-disabled synthesis turn (`src/tools/subagent.rs`)**: Injects a budget notice at `max_steps - 2` prompting the sub-agent to stop broad exploration and synthesize findings, and if `max_steps` is still exhausted while calling tools, executes one final synthesis turn with tools disabled (`[]`) so scouts always return an evidence-backed report instead of cutting off with a raw tool dump. Also enables `find` and `archive` in Scout's read-only tool allowlist.
- **Fix, `{a,b}` brace expansion in `glob` (`src/tools/search.rs`)**: Added `expand_glob_braces` (supporting single, multiple, and nested brace groups, capped at 64 expansions) and wired it into both `glob_pattern_matches` (native fallback) and `exec_glob` (`rg -g`), so patterns like `src/**/*.{ts,tsx}` match in a single call.

## v0.2.29 (2026-12-01) — Built-In `find` Code Discovery, `archive` Session History & `eval` Discipline

### omp-Inspired Ergonomics in Pure Rust (`src/tools/find.rs`, `src/tools/archive.rs`, `src/tools/mod.rs`, `src/tools/schema.rs`, `src/memory.rs`)
- **New, `find` ranked behavioral code discovery (`src/tools/find.rs`)**: Pure-Rust zero-dependency workspace scanner that takes a plain-language `query` plus optional verbatim `keywords` and `path`, scores files and 18-line windows by path match, declaration lines, keyword density, and multi-term coverage, and returns ranked `path:start-end (score) snippet` hits ready for `read`. Parallel-safe in read-only batches.
- **New, `archive` read-only session history tool (`src/tools/archive.rs`)**: Inspect `~/.spavn/sessions/*.jsonl` directly with `op='sessions'` (recent listing + filter), `op='search'` (full-text search with snippets), `op='transcript'` (compact turn-by-turn transcript with folded tool summaries within a char budget), and `op='stats'` (tool call counts, error rates, and harness compaction/artifact telemetry).
- **New, context-clean analysis guidance (`src/memory.rs`)**: Updated `FULL_CONSTITUTION` and `COMPACT_CONSTITUTION` to route multi-step JSON/XML/log inspection through persistent `eval` kernels, unknown code discovery through `find`, and past-session lookups through `archive`.

## v0.2.28 (2026-12-01) — Workspace-Anchored File CWD, Long-Session Semantic Compact & Artifact Precision

### Harness Stability & Context Hygiene (`src/tools/mod.rs`, `src/turn.rs`, `src/session.rs`, `src/spavn_engine.rs`)
- **Fix, workspace-anchored file path & sandbox resolution (`src/tools/mod.rs`, `src/turn.rs`, `src/tools/tests.rs`)**: Added `ToolContext::effective_workspace_cwd()` and updated `resolve_local_path`, `enforce_path`, `is_prompt_free`, and the Zero-Stop Verification Gate so `bash` `cd` into a project subdirectory (e.g. `backend/`, `panel/`) no longer turns workspace-relative paths into doubled paths (`backend/backend/worker.py`) or narrows the sandbox off sibling directories, while still following external `cd` targets outside the workspace.
- **Fix, long-session LLM semantic auto-compact (`src/session.rs`)**: Removed the `messages.len() <= 80` gate in `should_use_llm_compact` that silently disabled semantic compaction on long cloud sessions; enriched the compactor handoff prompt to preserve runtime infra/container/host names, key file symbols, verified commands, and failed dead ends; bounded transcript input (`MAX_COMPACT_TRANSCRIPT_LINES = 18`, `MAX_COMPACT_PROMPT_TRANSCRIPT_CHARS = 10_000`) and bumped `touched_tools` to `32` so repeated compactions never balloon.
- **Fix, tighter knowledge artifact relevance (`src/spavn_engine.rs`)**: Expanded Turkish/English conversational stopwords, excluded generic path segments (`backend`, `src`, `config`, `json`, etc.) from specific file hits, raised summary-only match threshold to `>= 3` terms, and blocked out-of-workspace artifacts (e.g. `~/.spavn/config.json`) unless explicitly named.

## v0.2.27 (2026-11-28) — Persistent Browser Sessions, Turn Branching & Multi-File Tag Edits

### Browser, Edit & Session Upgrades (`src/tools/browser.rs`, `src/tools/schema.rs`, `src/slash_commands.rs`)
- **New, persistent multi-turn `browser` session (`src/tools/browser.rs`, `src/tools/schema.rs`)**: Keeps one long-lived headless Chrome + CDP bridge process across turns so cookies, login state, DOM, and localStorage persist; subsequent `text`/`screenshot`/`click`/`fill`/`eval_js` calls may omit `url` to act on the open tab, and `op='close'` / `reset: true` cleanly shut down the session.
- **New, `/tree` and `/fork <N>` session branching (`src/slash_commands.rs`)**: `/tree` (or `/fork list`) lists all user turns in the active session; `/fork <N>` clones and branches the session up to turn `#N` into a new file while keeping the original session intact.
- **New, multi-file line-range & snapshot-tag `edit` schema (`src/tools/schema.rs`, `src/tools/tests.rs`)**: `edit(files=[...])` now exposes `start_line`, `end_line`, `insert_after_line`, and `tag` per entry (with `old_text` optional), enabling atomic multi-file line-range edits with stale-tag rollback.

## v0.2.26 (2026-11-28) — Persistent `eval` Kernels & Built-In `browser` Tool

### New First-Class Tools (`src/tools/eval.rs`, `src/tools/browser.rs`, `src/tools/mod.rs`, `src/tools/schema.rs`)
- **New, persistent `eval` tool (`py` / `js`)**: Long-lived stateful Python 3 and Node/Bun REPL kernels over newline-delimited JSON stdio — variables, imports, and helper functions survive across calls with expression value display, `reset: true`, per-cell timeouts, SAFE approval, PLAN lock, and automatic crash/timeout recovery.
- **New, built-in `browser` tool (Chrome/Chromium headless + CDP)**: Renders JS-heavy web pages and `localhost` dev servers without extra Rust crates; supports `open`/`text`, `screenshot` (PNG decoded straight into multimodal vision context), and interactive CDP actions (`click`, `fill`, `selector`, `eval_js`) with egress protection blocking `file://` and cloud metadata endpoints.

## v0.2.25 (2026-11-28) — Precision Artifact Recall & Web Research Discipline

### Context Recall, Edit Safety & Direct URL/Vision Read (`src/spavn_engine.rs`, `src/tools/read.rs`, `src/tools/edit.rs`, `src/http.rs`, `src/memory.rs`, `src/main.rs`)
- **New, snapshot-tag `read` + `edit(tag=...)` guard (`src/tools/read.rs`, `src/tools/edit.rs`, `src/tools/schema.rs`)**: `read` now prepends a 4-hex content hash header `[path#XXXX]` and `edit` returns the updated tag; passing `tag` to single or multi-hunk `edit` rejects stale edits with `[FS_STALE_TAG]` if the file changed underneath.
- **New, direct `http(s)://` URL & image support in `read` (`src/tools/read.rs`, `src/http.rs`, `src/tools/schema.rs`)**: `read` fetches public `http(s)://` pages and images directly via SSRF-pinned `http::get_bytes_public` and attaches fetched images straight to multimodal vision context — eliminating `bash curl -o /tmp/...` round trips and temp-file clutter.
- **Fix, clean role dispatch on non-code prompts (`src/spavn_engine.rs`, `src/main.rs`)**: Added `dispatch_optional_role_from_prompt` so `Auto` mode no longer prepends `[SPAVN ROLE: CODER]` to general chat, research, or bare-URL turns while keeping explicit `/role` overrides and keyword-matched engineering roles intact.
- **Fix, whole-token artifact recall & URL stripping (`src/spavn_engine.rs`)**: `extract_artifact_query_terms` strips `http(s)://` URLs before tokenizing and `retrieve_relevant_artifacts` uses exact token matching with specificity guards (`>= 4` chars or path punctuation for file hits, `>= 2` summary hits), preventing unrelated repo artifacts from leaking into general or home-directory sessions.
- **New, web research & constraint discipline (`src/memory.rs`)**: Added explicit guidance to `FULL_CONSTITUTION` and `COMPACT_CONSTITUTION` to preserve Turn-1 user constraints, use targeted `site:` queries for regional/marketplace lookups, cap redundant search rounds, and avoid retrying 403/404/429 URLs.

## v0.2.24 (2026-11-28) — Harness Guardrails, First-Class MCP & Desktop Bridge

### Execution & Tools (`src/turn.rs`, `src/tools/mod.rs`, `src/tools/search.rs`, `src/tools/schema.rs`)
- **New, parallel read batches in AUTO**: workspace `read`/`search`/`glob` and `web`/`skill` calls batch in AUTO too; a call whose path could reach the approval prompt (outside the workspace, secret paths) stays serial.
- **New, `ast_grep` tool**: structural search and rewrite via the optional `ast-grep` binary. Previews with `apply=false`; a rewrite honors PLAN lock, write path policy, SAFE approval and the stale-file guard, pushes one undo snapshot per file, restores files on failure, and feeds the verification gate. `sg` is only used when it identifies as ast-grep (on Linux it is usually shadow-utils).
- **New, `ask` tool**: clarifying question with options; returns the default without blocking when no human can answer (headless, bridge, sub-agent, no TTY).

### MCP (`src/tools/mcp_subagent.rs`, `src/tools/schema.rs`)
- **New, first-class MCP tools** `mcp__<server>__<tool>` with real input schemas, discovered once per process in parallel. Calls are routed by the recorded server/tool names. Servers above 24 tools (or past 48 total) stay behind `lsp op='mcp'`. Mutating tools are hidden from PLAN and refused at call time.

### Cost, Recovery & Isolation (`src/state.rs`, `src/router/openai.rs`, `src/router/anthropic.rs`, `src/session.rs`, `src/tools/shell.rs`)
- **New, `--warn-cost` / `--max-cost`** (`SPAVN_WARN_COST` / `SPAVN_MAX_COST`): one meter for every model call, recorded in `stream_chat_completion`, so local retries, cloud fallback and sub-agents are all counted.
- **Fix, Anthropic prompt-cache tokens**: `cache_read_input_tokens` and `cache_creation_input_tokens` now count toward prompt tokens; they were previously dropped.
- **New, `--restore [session]`**: tool calls left without a result by a crash get a synthetic interrupted result (so providers accept the transcript), then the unfinished turn resumes. Any loaded session is repaired the same way.
- **New, `--sandbox`** (`SPAVN_SANDBOX=1`): `bash` and `py`/`js` scripts run under macOS `sandbox-exec` or Linux `bwrap`, writes confined to the workspace and temp dirs, `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.netrc`, docker credentials and spavn secrets unreadable, provider/cloud API keys removed from the environment. Fails closed when no sandbox runtime exists.

### Desktop Bridge (`src/main.rs`, `src/turn.rs`)
- **New, `--bridge <unix-socket>`**: drives turns from the desktop host and streams `session.ready`, `turn.started`, thinking/message deltas, `message.final`, `tool.started`, `tool.finished`, `usage`, approvals, `error`, `turn.finished` (with real step count), `bridge.closed`. The session lock is not held across a turn, so `state.get` and `approval.answer` are served mid-turn. Incremental `tool.output` chunks are not streamed yet.

## v0.2.23 (2026-11-23) — Live Provider Auto-Discovery & Multi-Token Model Picker

### Provider Discovery & Picker UX (`src/config.rs`, `src/router/mod.rs`, `src/hud/menus.rs`, `src/hud/pickers.rs`, `src/main.rs`)
- **New, zero-latency provider `/v1/models` auto-discovery (`src/config.rs`, `src/router/mod.rs`, `src/main.rs`)**: Providers with `"auto_discover": true` (and optional `"discover_filter": "gemini|claude"`) automatically discover live models, display names, and context windows into `~/.spavn/provider_models_cache.json` using stale-while-revalidate background refresh (0ms startup), preserving user-defined short aliases (`key`) and namespacing cross-provider collisions.
- **New, non-blocking model picker with multi-token search (`src/hud/menus.rs`, `src/hud/pickers.rs`)**: Added multi-token filtering across display name, key, badge, and description in `/model`; refreshes loopback providers immediately while keeping remote provider discovery non-blocking in the background.
- **Fix, per-provider probe TTL & prefix resolution (`src/router/mod.rs`)**: Tracked probe timestamps per provider to prevent loopback refreshes from extending remote provider TTLs or rewriting unchanged cache files, used strict `url_host` loopback detection, and supported `provider:model` prefix matching during lazy auto-discovery fallback.

## v0.2.21 (2026-11-19) — Cloud Prefix-Cache Preservation, Artifact Recall Filtering & Safe HTML Stripping

### Harness, Context & Web Tool Hardening (`src/turn.rs`, `src/harness.rs`, `src/spavn_engine.rs`, `src/router/mod.rs`, `src/tools/web.rs`)
- **Perf, cloud prefix-cache preservation (`src/turn.rs`, `src/harness.rs`)**: Stabilized system/prefix message structure across turns so cloud prompt caches (Anthropic/OpenAI/Gemini) stay warm instead of busting on per-turn volatile injections.
- **Fix, spurious auto-compaction loop (`src/turn.rs`)**: Fixed swapped `(message_count, compact_threshold)` arguments in `should_full_compact` and refreshed `effective_tok` / `last_observed_total_tokens` after `prune_old_tool_outputs` so normal turns no longer trigger repeated full compactions.
- **Fix, noisy artifact recall filtering (`src/spavn_engine.rs`)**: Filtered low-signal/noisy artifact recall matches so irrelevant tool outputs do not pollute the active turn context.
- **New, Neon context limit (`src/router/mod.rs`)**: Added explicit context window metadata for Neon endpoints.
- **Fix, UTF-8 safe HTML stripping (`src/tools/web.rs`)**: Switched `strip_html_to_clean_text` to `to_ascii_lowercase()` with char-boundary-safe slicing, preventing panics on multi-byte Unicode characters (e.g. Turkish `İ`) during HTML tag stripping.

## v0.2.20 (2026-11-16) — Universal Multi-Language & Binary-Artifact Reality Gate

### Expanded Anti-Dummy & Stub Detection Across Mobile, Web, Backend & Media (`src/tools/edit.rs`)
- **New, mobile & full-stack ecosystem coverage**: Extended `check_unfinished_placeholders` to `.dart` (`throw UnimplementedError`), `.swift` (`fatalError("TODO")`), `.kt`/`.kts` (`TODO(...)`), `.java` (`UnsupportedOperationException`), `.cs` (`NotImplementedException`), `.vue`, `.svelte`, `.rb`, `.php`, `.sql`, `.lua`, `.ex`, `.scala`, and `CMakeLists.txt` while exempting ecosystem test directories and filenames (`/test/`, `/__mocks__/`, `*_test.dart`, `*Test.kt`, `*Test.java`, `*Tests.swift`, `*Tests.cs`, `*_spec.rb`).
- **New, Python & web mock shortcut detection**: Flags inline Python stub bodies (`pass # TODO`, `return None # placeholder`, `return {} # mock`) without false-positiving on legitimate `except ...: pass` handlers, plus EN/TR lazy mock comment admissions (`mock data for now`, `hardcoded dummy`, `oluştur (dummy)`, `sahte çıktı`).
- **New, universal fake binary/media/DB artifact guard**: Catches plain-text `echo`/`printf` redirects and `touch` commands targeting compiled, document, media, archive, or database outputs (`.pdf`, `.mp4`, `.png`, `.jpg`, `.webp`, `.zip`, `.tar.gz`, `.sqlite`, `.db`, `.wasm`, `.apk`, `.ipa`, `.jar`, `.whl`, `.so`, `.dylib`, `.dll`, `.exe`, `vmlinux`) even when the string does not contain `"dummy"`.

## v0.2.19 (2026-11-16) — Local LLM Precision Harness, Anti-Dummy Reality Gate & Mutation-Aware Loop Guard

### Local Model Exact-Anchor Schema, Anti-Dummy Detection & Loop Guard Hardening (`src/tools/schema.rs`, `src/tools/edit.rs`, `src/turn.rs`, `src/memory.rs`)
- **Fix, mutation-aware Loop Guard (`src/turn.rs`)**: `reset_stale_sigs_after_mutation` previously wiped the mutated tool's own repeat counter after every successful `write`/`edit`, allowing local models to rewrite or drift-edit the same file indefinitely without hitting `Warn=3` / `Block=4` / `StopTurn=6`. Only read-only signatures targeting that path are cleared on mutation, and a new path-level mutation cap escalates at 8 (`Warn`), 10 (`Block`), and 12 (`StopTurn`) unverified rewrites of the same file.
- **New, blind-edit discipline (`src/turn.rs`)**: Editing the same file 3+ times consecutively without running a `bash` build or test check injects `[SPAVN EDIT DISCIPLINE]` requiring compiler/test verification before further rewrites; running `bash` resets the per-path streak.
- **New, local exact-anchor `edit` schema (`src/tools/schema.rs`)**: When targeting a local model (`is_local`), `start_line` and `end_line` are omitted from the `edit` tool schema and `required: ["path", "old_text", "new_text"]` is enforced at the JSON grammar level, eliminating small-model line-number arithmetic drift and duplicated file tails.
- **New, dual-layer Anti-Dummy & Stub Reality Gate (`src/tools/edit.rs`)**: Expanded `check_unfinished_placeholders` across source and build files (`Makefile`, `Dockerfile`, `.sh`, `.rs`, `.py`, `.go`, `.ts`, `.c`, etc., skipping test files) to catch fake build artifacts (`echo "dummy" > ...`, `touch *.bin/vmlinux`), `todo!()`, `unimplemented!()`, `raise NotImplementedError`, `panic("TODO")`, and `TODO: implement` both inline on `edit`/`write` and at the turn-end Zero-Stop Gate.
- **Prompt (`src/memory.rs`)**: Added an explicit missing-toolchain rule to `COMPACT_CONSTITUTION` instructing local models to report missing compilers/emulators instead of fabricating placeholder outputs.

## v0.2.18 (2026-11-15) — Zero-Config Ollama Context Safety & Live Sync

### Ollama VRAM-Safe Context Window, `num_ctx` Negotiation & Live Sync (`data/byok_catalog.json`, `src/router/mod.rs`, `src/router/openai.rs`)
- **Fix**: Re-anchored the built-in Ollama catalog and local Ollama fallback context budget from `65536` / `131072` to a VRAM-safe **`32768` (32k)** ceiling so 24 GiB GPUs no longer face silent truncation or CPU offloading out of the box.
- **New**: Spavn now explicitly sends `"num_ctx"` in OpenAI-compatible request payloads targeting Ollama endpoints (`:11434` / `ollama`).
- **New**: Added non-blocking live context probing (`GET /api/ps` for actual VRAM-allocated `context_length`, falling back to `POST /api/show` Modelfile `PARAMETER num_ctx`) with an in-memory cache refreshed after each Ollama response, keeping Spavn's context budget and compactor in sync with the server's real allocation.

## v0.2.17 (2026-11-15) — Session-Scoped Model Selection, Verified Self-Update & Eval Harness

### Last Model Seeds New Terminals, Safer Config Writes, Heredoc Guard Fix (`src/config.rs`, `src/session.rs`, `src/main.rs`, `src/guard.rs`)
- **New**: The model picked in any terminal is remembered in `~/.spavn/last_model` and starts the next new terminal. Start-up order is `SPAVN_MODEL`, then the last model, then the `/default` pin. Only real sessions (inside the sessions directory) update it.
- **Fix, `config.json` corruption**: `save_user_config` wrote the file in place, so another terminal could read it half-written and fall back to defaults. It now writes a temp file and renames it (0600). Session model files use the same path.
- **Fix, lost updates**: Two terminals doing load → change → save overwrote each other. `update_user_config(|cfg| ..)` re-reads the file under a `config.json.lock` file (stale after 5 s) and saves; `/default`, `/en`/`/tr`, language and busy-input pickers and local-server discovery use it. The custom-provider wizard adds its provider through the same locked update, so it no longer overwrites another terminal's edits.
- **CI**: New manual workflow `.github/workflows/eval.yml` (`workflow_dispatch`, inputs `model`, `filter`, `repeat`) builds `spavn-eval`, runs it with the `ANTHROPIC_API_KEY` secret and uploads `eval-results.jsonl`. It fails fast when the secret is missing, so it cannot report a fake green.
- **Fix, security (`guard.rs`)**: The shell tokenizer dropped everything after a heredoc marker on the same line, so `cat <<EOF && rm -rf ~` hid the `rm`. It also read `<<<` as a heredoc and swallowed the following lines. The rest of the line is now scanned, here-strings are plain redirects, an unquoted heredoc body with `$(..)` or backticks or an unterminated one needs approval, and a quoted `<<'EOF'` body stays inert.
- **Tests**: `SPAVN_LANG` / `SPAVN_HOME` tests moved to `tests/` (own process) so they stop racing parallel unit tests. New tests cover the heredoc cases, `last_model` and 8 concurrent config updates.
- **CI**: `cargo fmt` and the `type TapHandles` clippy warning fixed; `data/`, `evals/` and `src/bin/` are now tracked (`data/byok_catalog.json` is embedded with `include_str!`, so a clean checkout did not build without it).

### Self-Update SHA-256 Verification, Channel Guard, Session Auto-Title Fix, Eval Fixture & Windows CI (`src/update.rs`, `src/slash_commands.rs`, `src/main.rs`, `src/session_title.rs`, `src/config.rs`, `Cargo.toml`, `.github/workflows/ci.yml`)
- **Security (`src/update.rs`, `src/slash_commands.rs`)**: Both `spavn update` and `/update` now verify the downloaded tarball against its published `.sha256` sidecar using a pure-Rust FIPS 180-4 SHA-256 digest before extracting. Any digest mismatch aborts the upgrade.
- **Fix, Homebrew/Cargo shadowing (`src/update.rs`, `src/slash_commands.rs`)**: Self-update no longer writes a duplicate binary into `~/.local/bin/spavn` when the running executable belongs to Homebrew or `cargo install`; it prints the matching package-manager upgrade command instead, and honours `SPAVN_INSTALL_DIR` / the running binary's own directory on script installs.
- **Fix, dead session auto-titling (`src/main.rs`, `src/session_title.rs`, `src/slash_commands.rs`)**: `spawn_auto_title` checked `messages.is_empty()`, which was never true because sessions start with a `system` message. It now checks `!messages.iter().any(|m| m.role == "user")`, and `/new` and `/resume` reset the sticky title so an earlier session's title does not carry over.
- **Fix, single-binary `cargo install` & `cargo run` (`Cargo.toml`, `.github/workflows/`)**: Added `default-run = "spavn"` and gated `spavn-eval` behind `--features eval` so `cargo run` works again and `cargo install` installs only `spavn` as documented.
- **Fix, missing eval fixture & portable timeout (`evals/`, `.gitignore`)**: Un-ignored `evals/tasks/x-find-and-fix-from-log/repo/failure.log` (previously swallowed by `*.log`) and switched `hard-performance` from GNU `timeout` to Python's built-in `subprocess` timeout so macOS runs without `coreutils`.
- **Fix, atomic secret/config temp files (`src/config.rs`)**: `write_atomic` creates `0600` temp files from `open()` with a per-call sequence counter (preventing same-process thread collisions and stem collisions), and `upsert_spavn_secret` writes `secrets.env` through `write_atomic`.
- **CI & Packaging (`.github/workflows/ci.yml`, `packaging/homebrew/Formula/spavn.rb`, `install.sh`)**: Added `windows-latest` clippy + release smoke check to CI, guarded Unix-only unit tests with `#[cfg(unix)]`, synced `Formula/spavn.rb` to `0.2.16` checksums, and surfaced build logs on `install.sh` Cargo fallback failure.

### Desktop Bridge Compiled, Installer Checksum, Docs Corrected (`src/lib.rs`, `src/bridge.rs`, `src/events.rs`, `src/state.rs`, `src/turn.rs`, `src/slash_commands.rs`, `install.sh`, `README.md`, `docs/index.html`)
- **Fix, dead code**: `src/bridge.rs` and `src/events.rs` were never declared in `lib.rs`, so they had not been compiled or tested since v0.2.0. They are now modules (`bridge` on Unix only). Two functions they called did not exist and were added: `events::current_seq` and `state::request_soft_stop`, which the turn loop honours between tool batches.
- **Docs**: No `--rpc` flag has ever existed, but the README and the docs site described one. Both now say the desktop bridge is not shipped: no flag starts it and the turn loop does not publish events yet. The module trees match the real files, and `/copy` and `/jobs` are listed.
- **Security (`install.sh`)**: The downloaded archive is checked against its published `.sha256`. A mismatch aborts the install; a missing sidecar or hashing tool only warns.
- **Fix, tests touching the real home**: The `link_alias` test repointed the real `~/bin/spavn` and `~/bin/spvn` at a deleted temp directory on every `cargo test`. The `~/bin` directory is now a parameter and tests pass their own.
- **Tests**: The event-name test required a dot in every name, which `usage`, `notice` and `error` do not have; it now checks against the protocol catalogue and covers every variant. A wrong timestamp constant in the RFC 3339 test is fixed.

### `/model` No Longer Leaks Across Terminals (`src/session.rs`, `src/slash_commands.rs`, `src/main.rs`, `src/bridge.rs`, `src/hud/dock.rs`)
- **Bug**: Every `/model` switch overwrote `default_model` in `~/.spavn/config.json`, so whichever model you picked last in any terminal became the model for every new terminal.
- **Fix**: Model switches made with `/model`, `/model <key>`, `/local` and `/byok` now apply only to the current session. The choice is saved in a `session-X.model` file next to the session's `.jsonl`. `--resume`, `--continue`, `/resume` and the bridge `session.load` reopen a session on its own saved model. An explicit `-m` or `SPAVN_MODEL` still takes priority. `/new` and `/fork` start with the active model.
- **New**: `/default` (alias `/model default`) saves the active model as `default_model`, the starting model for new sessions. First-run onboarding still sets `default_model`.

### Eval Harness (`src/bin/spavn_eval.rs`, `evals/tasks/`)
- **New binary `spavn-eval`**: Runs the agent against a directory of small tasks and prints a pass rate, so a harness change can be judged by a number instead of by feel. Each task is `evals/tasks/<name>/task.json` (`prompt`, `verify`, `tags`) plus a `repo/` fixture.
- **How a task runs**: The fixture is copied to a scratch directory and `spavn -j -a auto -p <prompt>` runs there as its own process, because the agent keeps process-wide state. Afterwards `verify` runs and decides pass or fail from the files on disk, not from what the agent claims. A run that crashes but still fixed the code counts as a pass.
- **Guards against a flattering score**: A task whose `verify` already passes before the agent starts is reported as `broken-fixture` and left out of the rate. A per-task timeout kills a stuck agent (`timeout`). Exit code is 0 only when every counted task passed.
- **Comparing runs**: `-m <model>` picks the model, `-f <text>` filters by name or tag, `-o <file>` appends one JSON line per task, `--list` shows the selection.
- **First 10 tasks**: 4 bug fixes (off-by-one, mutable default, wrong operator, a cause in a different file), 3 features (`slugify`, an LRU cache, a CLI flag), 2 refactors (dedupe, a rename across files) and 1 parser edge-case fix. Every task was checked to fail on the untouched fixture and to pass with a reference fix. They need `python3` on `PATH`.
- **6 harder tasks (`hard-*`)**: a spec-driven semver comparison, a topological sort with an exact cycle message, a keyword-only signature migration across 5 call sites (aliased imports, a multi-line call), an atomic-transfer bug, an O(n²) to O(n) rewrite under a 60 s limit, and writing tests that must kill 6 mutants (`check_mutants.py`). Each fails untouched and passes with a reference solution.
- **Baseline**: `claude-sonnet-5-5-medium` passed 10/10 on the first set (about 6 s per task) and 6/6 on the hard set. These tasks do not separate strong models; they are meant to separate local models and to catch regressions.
- **Repeats**: `-n <count>` runs every task that many times, each in a fresh scratch directory, and prints a per-task pass rate. Every JSONL line carries its `attempt` number. Checked with a fake agent that fails every other run (2/4).
- **10 more tasks (`x-*`)**: a bug report that points at the wrong place, shared state that only breaks when the whole suite runs, one cause behind a crash in a 4-file chain, implementing from tests with no spec, a one-line fix inside a 60-function file, a bug fix in a failure log, and four non-Python tasks (JavaScript bug fix and `debounce`, Rust range merge and duration parser). Each fails untouched and passes with a reference solution.
- **Result on the 10 new tasks**: `claude-sonnet-5-5-medium` passed 30/30 over 3 repeats each. The `-f x-` filter also matched 5 older tasks (`bugfix-*`, `fix-failing-edge-cases`), which passed 15/15, so the run was 45/45. All 26 tasks have now passed with this model. The set still does not separate a strong model; it is a regression guard and a floor for weaker models.
- **Fixes found by the first real run**: a relative `--spavn` path stopped resolving once the agent started in the scratch directory, so it is now made absolute. The JSONL `model` field falls back to the model the agent reported.

### Architecture Cleanup (`src/slash_commands.rs`, `src/config.rs`, `data/byok_catalog.json`, `tests/`)
- **Slash commands as a handler table**: `dispatch_slash_command` was one 1,500-line function with 54 chained `if input == ...` blocks. Each block is now its own `cmd_*` function listed in `SLASH_HANDLERS`, tried in order. The order is unchanged, so `/model default` still wins over `/model <key>`. Adding a command means writing one function and one table entry.
- **One context argument instead of twelve**: `dispatch_slash_command(input, &mut SlashCtx)`. The terminal loop, the bridge and the tests each build a `SlashCtx` instead of passing eleven separate `&mut` parameters.
- **Cached `load_user_config()`**: About 45 call sites (every `resolve_endpoint`, tool call and picker) re-read and re-parsed `config.json` and `models.yml` each time. The result is now cached and rebuilt when either file's modification time or size changes, or when `HOME`, `SPAVN_MODEL`, `SPAVN_LANG`, `LANG` or `LC_ALL` change. `save_user_config` clears the cache, and edits made outside the process are still picked up on the next call.
- **Model catalog is data**: `builtin_byok_catalog()` was 916 lines of Rust. The 30 providers and 75 models now live in `data/byok_catalog.json`, embedded at compile time with `include_str!`. The JSON was exported from the old Rust catalog and compared for equality before the Rust was removed. A unit test fails the build on a duplicate id, an empty model list or a missing core provider, so a bad edit cannot ship an empty picker.
- **End-to-end tests (`tests/model_persistence.rs`)**: Run the real binary and the config/session API against a scratch `SPAVN_HOME`. They cover: a session's model switch leaves `default_model` alone, a new session does not inherit another session's model, the cache sees both saves and outside edits, and `--version` / `--help` run.

## 2026-11-08 — `v0.2.10`: Seamless `/provider` & `/model` Hub, Masked Key Entry, Live `/v1/models` Discovery & Local Port Scanner

### Interactive Menu Live Search & `/provider` Hub (`src/hud/menus.rs`, `src/hud/pickers.rs`, `src/router/mod.rs`, `src/main.rs`)
- **Uninterrupted Live Typing in `select_interactive_menu`**: Removed the single-byte `q`, `k`, and `j` shortcuts when `query` was empty so typing queries starting with `q` (e.g. `qwen`), `k` (`kimi`), or `j` never exits the menu or hijacks navigation. Upgraded input decoding to full UTF-8 (`std::str::from_utf8`) so multi-byte Turkish characters and pasted strings filter immediately.
- **Masked API Key Entry (`prompt_secret_line`)**: Entering or pasting API keys in `/provider`, `/login`, `/byok`, or `/model` now masks characters in real time (`sk-p••••••••••••cdef`) while keeping `'o'` / `'open'` visible for one-keystroke browser portal launch and supporting `Backspace`, `Ctrl+U`, and `Esc`.
- **Inline Key Prompt from `/model`**: Selecting a locked BYOK provider model directly inside `/model` now prompts for and saves its API key on the spot instead of requiring a separate `/byok` run.
- **Automatic Local Server Port Scanning (`probe_local_endpoints`)**: Automatically probes standard local LLM ports (`11434` Ollama, `1234` LM Studio, `8080` llama.cpp / llama-swap / MLX, `8000` vLLM / SGLang) with a sub-millisecond localhost TCP pre-check (`120ms` timeout) and persists discovered endpoints. If no local server is running on standard ports, `/provider` → `Local Server` prompts for a custom local/LAN URL.
- **Live `/v1/models` Discovery (`fetch_remote_models`)**: Custom and built-in providers query `/v1/models` (OpenAIBearer and Anthropic `x-api-key` headers) to auto-discover live server models alongside the curated catalog.
- **Provider-Prefixed Endpoint Routing, Updated 2026 BYOK Catalog & First-Run Persistence**: Updated `builtin_byok_catalog()` and context-window routing for Anthropic (`claude-sonnet-5-5`, `claude-opus-5-5`, `claude-fable-5-1`, `claude-haiku-5-5` — all 1M context), OpenAI (`gpt-6.1-sol`, `gpt-6-astra`, `gpt-6.1-terra`, `gpt-6-luna`, `gpt-5.6-sol`, `gpt-5.5` — 1.05M context, plus `gpt-5.4` / `gpt-5.4-mini`), Google Gemini (`gemini-4-argon`, `gemini-3.8-flash`, `gemini-3.6-flash`, `gemini-3.5-flash-lite` — 1M context, replacing deprecated 2.5 IDs), DeepSeek (`deepseek-v4-pro`, `deepseek-flash` — 1M context), Z.ai GLM (`glm-5.3`, `glm-5.3-flash`, `glm-5.1`), Groq LPU (`openai/gpt-oss-120b`, `qwen/qwen3.8-27b`, `minimaxai/minimax-m2.7`, `llama-3.3-70b-versatile`), and OpenRouter. Selecting a model from a built-in BYOK group emits `<provider_id>:<model_key>` for unambiguous routing, and first-run onboarding persists `cfg.default_model`.

## 2026-11-08 — `v0.2.9`: Claim Gate & Loop Guard, Keyless Web Search Chain, Verbatim Compaction, Real LSP Client & Isolated Worktree Sub-Agents

### Built-in Web Search With Provider Fallback (`src/tools/web_search.rs`, `src/tools/web.rs`, `src/http.rs`, `src/config.rs`)
- **Bug**: `web op=search` refused to run unless the user had set up an MCP search backend. Sessions with no backend never got a single search result.
- **Fix**: Search now goes through an ordered provider chain with automatic fallback. With no API key it uses public keyless search APIs: Parallel's public MCP, Exa's public MCP, then Firecrawl's keyless search. Next come a configured SearXNG instance and the DuckDuckGo, Yahoo and Brave HTML scrapers. Setting `TAVILY_API_KEY` or `BRAVE_API_KEY` puts that API first. `EXA_API_KEY` and `FIRECRAWL_API_KEY` switch those providers to their authenticated APIs. Errors, rate limits and empty results pass the query to the next provider, and the answer lists every provider that failed before it. `webSearchProviders` sets the order (an empty list turns search off). The tool takes `limit` and `recency`. A configured MCP search backend is still tried first.

### Claim Gate & Verification Levels (`src/harness.rs`, `src/turn.rs`, `src/memory.rs`)
- **Bug**: In 19 of 29 logged turns that ended with "düzelttim / kalıcı / çözüldü", nothing was run after the last edit, and any passing compile command counted as proof.
- **Fix**: Each turn records the strongest check run after the last mutation: `None < Compile < Test < Runtime`. A final answer that claims success while the level is below `Test` is sent back once or twice: the model must run a real test/smoke or say plainly what was not verified. If no real check follows, the answer is accepted with a visible `⚠ Doğrulama: … (davranış test edilmedi)` footer. An honest "not tested" disclosure, or a prompt that forbids running commands, is accepted without forcing a run. The legacy verification nudge no longer fires on top of the claim gate.
- **Failing tests stay failing**: when a test command fails in a turn, a later green run only counts as proof if it is the same command or a broader one. For example, `cargo test` clears a failed `cargo test parser`, but `pytest tests/a.py` does not clear a failed `pytest`. Until that happens, no shell call counts above `Compile`, including a passing run after an earlier green one. The gate message and footer name the command that is still failing (`⚠ Hâlâ başarısız / Still failing: …`). This footer appears even when the answer makes no success claim.
- **Loop guard**: identical calls warn at 3 repeats, are blocked (not executed) at 4, and stop the turn at 6. A repeated failing call with the same error counts as identical. Counters for a path reset when that path is edited, so re-reading after an edit is never blocked.

### Compaction Keeps User Messages Verbatim (`src/session.rs`)
- **Bug**: Earlier user messages were cut to 4 lines / 260 chars, so a later "canlıya al" could vanish while an earlier "canlıya alma" survived.
- **Fix**: Every real user message is carried verbatim in a numbered `[User Messages — verbatim, chronological; later messages override earlier ones]` section (16k-char budget; the last 8 messages and anything ≤500 chars are never cut). The section survives repeated compaction without nesting, and both the LLM and the local deterministic paths use it. The LLM summary must include `Constraints & Decisions (latest wins)`.

### Edit Safety & Go Workspaces (`src/tools/edit.rs`, `src/tools/mod.rs`, `src/spavn_engine.rs`)
- **Fix**: A text edit to a file that changed on disk since Spavn last read or wrote it now fails with `Edit error [FS_STALE_VERSION]`; before, it only warned. Spavn's own writes update the tracked version, so consecutive edits still succeed.
- **Fix**: `go.work` repos run `go vet ./...` inside each `use` module (preferring modules with modified files) and never at the workspace root, where it always failed.
- Fuzzy self-heal output now names the changed lines and the similarity score.

### Real Language Server Client (`src/tools/lsp.rs`, `src/tools/schema.rs`, `src/config.rs`)
- `lsp` is now a std-only LSP client (Content-Length JSON-RPC over stdio). It caches one server per workspace and supports `definition`, `references`, `hover`, `symbols`, `diagnostics`, `implementation`, `type_definition` and `workspace_symbol`. Defaults: rust-analyzer, typescript-language-server, pyright, gopls, clangd; override them with `lspServers` in `~/.spavn/config.json`.
- Server stderr is kept and shown when a server fails, including the rustup hint `rustup component add rust-analyzer`. Queries retry while the server is indexing, and URIs are normalized. The old ripgrep heuristic is used only when no server binary exists, and its output is labeled `[heuristic: …]`.

### Parallel, Isolated Sub-Agents (`src/tools/subagent.rs`)
- `subagent` runs up to 8 tasks concurrently. `scout` agents are read-only (24 steps by default); `worker` agents get full tools (40 steps by default, capped at 80) and a 15-minute timeout.
- In git repos each worker runs in its own `git worktree` seeded with the parent's uncommitted state. Its patch is applied with `git apply --check` followed by an atomic `git apply`. A conflicting patch touches nothing: it is saved to `~/.spavn/patches/<id>.patch` and reported. The worktree is always removed afterward.
- Under SAFE access, workers are refused because a background agent cannot ask for approval. Multiple workers are also refused in non-git directories. Model-call errors are reported instead of `(no tool activity recorded)`.

### Spill Retention (`src/spill.rs`, `src/main.rs`)
- **Bug**: `~/.spavn/tool-output/` kept only the newest 40 files across all sessions. One context-shake pass writes a spill per old tool result (52 in one observed turn), so it evicted spills other live sessions had just been handed and its own `recover:` paths — the model's next `read` hit `No such file`.
- **Fix**: Spills now live 7 days (`SPILL_MAX_AGE_MS`); oldest-first eviction only kicks in when the directory exceeds 256 MB (`SPILL_BUDGET_BYTES`), and never removes the newest file.

### Role Dispatch (`src/spavn_engine.rs`)
- **Bug**: Auto role keywords matched anywhere, including inside words and URLs: a SharePoint link to `Test Bulguları.xlsx` routed a comparison request to the TEST role ("write tests"); `latest`/`Authenticate` hit `test`/`auth`.
- **Fix**: A keyword must start a word (Turkish suffixes still match: `incelesene`, `testleri`), and URL tokens are ignored.

### MCP Transport & Truncation (`src/tools/mcp_subagent.rs`, `src/config.rs`, `src/tools/shell.rs`)
- **Fix**: The truncation notice printed its counts swapped (`first 18496 of 16000 chars`); it now reads `first <kept> of <total>`.
- **Fix**: HTTP MCP servers now send configured `headers` from `mcpServers`, parse both JSON and SSE (`text/event-stream`) responses, and report HTTP status errors cleanly instead of dumping raw bodies.
- **Fix**: Public `web op=fetch` calls now prompt only in `SAFE` mode, so read-only research during `PLAN` mode runs uninterrupted in `AUTO` and `SOVEREIGN`.

## 2026-11-07 — `v0.2.7`: Bottom-Pinned Input Dock, Mid-Turn Typing Persistence, Clean `/copy` Regions & Self-Update Fixes

### Bottom-Pinned Input Dock (`src/ansi.rs`, `src/hud/dock.rs`, `src/hud/input.rs`, `src/hud/mod.rs`)
- **Fix**: Eliminated the 3-row blank padding under `╰─` when no `/` or `@` completion popup is active so the idle input dock sits flush on the bottom terminal row just like the busy spinner dock.
- **Unanchored First-Frame Geometry**: `compute_dock_geometry(None, ...)` now moves up by `total - 1` rows from the bottom terminal row (`\x1b[999B` after reserving rows with `\n\n\n`) so the dock's bottom border lands exactly on the last row without scrolling or overwriting the final lines of assistant output. When a suggestion popup closes, the dock automatically re-anchors to the bottom row.

### Mid-Turn Typing Persistence (`src/hud/input.rs`, `src/hud/mod.rs`)
- **Fix**: `LiveSpinner` restarts across tool calls and multi-step LLM turns no longer clear `state.typing_buf` on intermediate `stop()` calls. Text typed while the agent is working remains visible in the input box across every tool transition and preserves trailing spaces until `take_spinner_draft()` hands it to `read_bottom_dock_input` at turn end.
- **Fix**: Removed an `else` branch in the multi-byte escape sequence loop that cleared `typing_buf` on unrecognized `ESC` sequences.

### Clean `/copy` Regions & Copy-Ready Prompt Discipline (`src/hud/mod.rs`, `src/slash_commands.rs`, `src/clipboard.rs`, `src/memory.rs`)
- **Interactive `/copy` Picker**: Section copies strip the `### Heading` line (used only as the menu label), unwrap single fenced code blocks without ```` ``` ```` markers, and strip `> ` blockquote prefixes and outer wrapping quotes (`"..."` / `“...”`) so copied options are immediately paste-ready.
- **System Constitution**: Added Rule #8 instructing models to place copy-ready replies, message drafts, prompts, and snippets inside fenced code blocks (` ```text `).

### Self-Update & Provider Routing Fixes (`src/update.rs`, `src/slash_commands.rs`, `src/hud/menus.rs`, `src/router/mod.rs`)
- **`src/update.rs`**: Stage the extracted binary before cleaning up the temporary archive directory (`base`) and match `"spavn"` first in `find_binary`.
- **`src/slash_commands.rs`**: Reset scroll region before `exec()` on `/update` and return `SlashOutcome::Handled` instead of exiting the TUI loop if `exec()` fails.
- **`src/hud/menus.rs` & `src/router/mod.rs`**: Disambiguate duplicate model keys across providers using `provider_id:key` so selecting a model from a secondary provider routes to the selected provider's `base_url`.

## 2026-11-07 — `v0.2.4`: Busy-Draft Preservation, HUD Polish & Markdown Expansion Fixes

### Busy-Draft Preservation (`src/hud/mod.rs`, `src/hud/input.rs`, `src/main.rs`)
- **Bug**: Text typed into the busy-spinner input while a turn was running was silently discarded when the spinner tore down — the main prompt re-opened with a `None` prefill and hours of mid-flight typing vanished ("şak diye siliniyor").
- **Fix**: New process-global draft slot (`SPINNER_DRAFT: Mutex<Option<String>>` + `take_spinner_draft()`). On spinner teardown, a non-empty `typing_buf` (plus cursor/selection/`is_typing` state) is transferred to the draft slot; the main prompt loop (`main.rs`) now feeds it back as `initial_prefill`. Draft is consume-once and survives every spinner→prompt transition (only a full process exit discards it).
- **Tests** (`hud::draft_tests`): empty-slot → `None`, consume-once semantics, last-write-wins overwrite — serialized behind a test lock since the slot is process-global.

### Markdown Link/Table Rendering Fixes (`src/markdown.rs`)
- **Nested-image links**: `[![img](imgurl)](linkurl)` now render correctly — the link-target scan no longer stops at the first `]` (image's closer) and mis-corrupts nested links (common in contributors/README tables).
- **Balanced bracket scanning** + probe regression: link/table inline expansion edge cases covered by probe-verified table cell rendering.

### Spinner & HUD Polish (`src/hud/input.rs`, `src/hud/mod.rs`, `src/hud/pickers.rs`, `src/session.rs`)
- Removed a provably dead clamp on `tail_start` (invariant already guarantees ≥ 1 via the teardown loop).
- Unified the duplicated `tr_en("Turkish", "English")` phase-label branches in the HUD into a single ternary; dropped the now-unused `is_en` import (`pickers.rs` picked up the tr_en import instead).
- `/model` picker busy-mode label and live-draft behavior kept intact.

### Context Quality (`src/turn.rs`, `src/session.rs`)
- This release rides on the `v0.2.3` model-aware prune budget (local models keep full tool output up to ~50% of window, cloud unchanged at ~25%).

## 2026-11-06 — `v0.2.3`: Local Model Context Retention Fix (Forget-on-Compaction)

### Root Cause — Early Skeletonization on Local Models (`src/turn.rs`)
- **Bug**: `compact_messages_for_model` computed the skeletonization budget as `(max_ctx_tokens / 4).clamp(4_000, 64_000)` for *all* models. For a 128k-window local model that threshold was **32k tokens (25% of the window)** — far too low. Compaction would hide prior tool results (`read`/`edit` output) before the turn anchor, and local models (which degrade badly on truncated context) forgot earlier work within a single session.
- **Fix**: Budget is now model-aware. Local models skeletonize only at ~**50% of the window** (`(max_ctx_tokens / 2).clamp(8_000, 96_000)`), cloud stays at ~**25%** (unchanged). Small-window local models are clamped to a sane 8k–96k range so they never get an oversized budget.

### Regression Tests (`src/turn.rs`)
- `local_prune_budget_keeps_full_tool_output_until_50pct_window`: 160 tool steps (~50k tokens) sit above the old 32k local budget but below the new ~65k one — must stay full (was skeletonizing, now preserved).
- `cloud_prune_budget_stays_at_25pct_window`: 240 tool steps (~74k tokens) past the 64k cloud budget still skeletonize — cloud behavior unchanged.

### Bundled Changes in This Release
- **In-session `/update` (`/upgrade`, `/upd`)**: On-demand version check with install-channel detection (Homebrew / cargo / `install.sh`).
- **Automatic update notice**: Single background release check on startup at `updateCheckIntervalHours` intervals; never downloads or executes code automatically.
- **i18n**: Remaining standalone Turkish strings wrapped in `tr_en()`.
- **Installer**: Fixed prebuilt-asset fetch and source-build fallback in `install.sh`.

## 2026-11-06 — `v0.2.0`: Modular Core, Autonomous Harness Intelligence, JSON-RPC 2.0 Bridge & Stale-File Guard

### Architecture & Desktop Bridge (`src/tools/`, `src/router/`, `src/hud/`, `src/bridge.rs`)
- **Modular Core**: Split monolithic `tools.rs`, `router.rs`, `hud/`, and `main.rs` into focused submodules (`tools/{edit,read,search,shell,mcp_subagent,schema,web}.rs`, `router/{anthropic,openai,vision}.rs`, `turn.rs`).
- **JSON-RPC 2.0 Bridge (`--rpc`, `bridge.rs`, `events.rs`, `approval.rs`)**: Added bidirectional stdio JSON-RPC 2.0 transport, structured `AgentEvent` emissions, and interactive tool approval plumbing for `spavn-desktop` (Tauri) and IDE extensions.
- **Terminal Title & Task Picker (`hud/title.rs`, `hud/pickers.rs`)**: Added terminal window title management (`WorkingGuard`) for live working state and an interactive arrow-key task picker for `/todo done`.

### Autonomous Harness Intelligence (`tools/edit.rs`, `tools/mod.rs`, `turn.rs`)
- **Signature & Arity-Aware Impact Graph**: Word-boundary caller matching (`contains_word_boundary_ident`) and parameter arity analysis (`extract_function_arity`) immediately flag external call sites affected by a function signature change (`[SPAVN Impact Graph — SIGNATURE ARITY SHIFT]`).
- **`FS_STALE_VERSION` Freshness Guard**: Tracks a 64-bit `FNV-1a` content digest (`read_hashes`) and `mtime` for every read or edited file; rejects blind `write` calls and line-range `edit` mutations when a file was modified externally since it was last read.
- **Canonical Argument & Transparent-Chain Loop Breaker (`canonical_tool_call_sig`)**: Normalizes JSON tool arguments independent of key ordering and treats side-channel tools (`memory`, `skill`) as transparent when detecting consecutive or alternating (`A-B-A-B`) tool loops.
- **AST-Aware Context Compaction & Budget-Relative Pruning**: Retains `fn`, `struct`, `enum`, `trait`, `def`, `class`, and `interface` signatures (`extract_compact_ast_skeleton`) when compacting older tool outputs, and scales the prune threshold dynamically with the model's context window (`max_ctx_tokens / 4`).
- **Zero-Dependency Search/Glob & Local-LLM Micro-Schema**: Native Rust directory/content search fallback when `rg` is absent, recursive `grep`/`find`/`cat` shell interceptor, and a dynamic 6-tool micro-schema (`tool_definitions_for_turn`) for local models.

## 2026-11-05 — Update Checker, crates.io & Homebrew Packaging

### Distribution Channels
- **`spavn.dev/install.sh` synchronized**: Updated the live installer script with atomic `mv`, macOS ad-hoc code-signing fix, and `SPAVN_LOCAL_BIN` support; verified `curl -fsSL https://spavn.dev/install.sh | sh` end to end.
- **Homebrew tap (`tugayoktayokay/homebrew-tap`)**: Enabled `brew install tugayoktayokay/tap/spavn`. `packaging/homebrew/sync-tap.sh <version> [tap-path]` downloads SHA-256 sidecars, rewrites the formula, and commits to the tap automatically.
- **Release workflow**: Automatically pushes the updated formula to `homebrew-tap` when `TAP_GITHUB_TOKEN` is configured, and skips cleanly otherwise.
- Verified SHA-256 parity across all distribution channels.

### Update Check (`update.rs`, `hud/mod.rs`, `slash_commands.rs`, `main.rs`)
- **Automatic update notice**: Performs a single background `GET` on startup at `updateCheckIntervalHours` intervals (default 24h) and displays the exact upgrade command when a newer release exists. Never downloads or executes code automatically.
- **In-session notice**: Parks completed background checks in `PENDING_NOTICE` and prints them cleanly on the next prompt redraw without announcing the same version twice (`should_park`).
- **`/update` (`/upgrade`, `/upd`)**: Immediate on-demand version check with install-channel detection (`/opt/homebrew/Cellar/...` → `brew upgrade spavn`, `~/.cargo/bin` → `cargo install spavn --locked --force`, `~/.local/bin` → `install.sh`).
- **Configuration**: `updateCheck`, `updateCheckIntervalHours`, `updateCheckUrl`, and `SPAVN_UPDATE_CHECK=0`, cached in `<spavn_dir>/update-check.json` (`0600`).

### Packaging & Fixes
- **crates.io**: Added `readme`, `homepage`, `documentation`, `keywords`, `categories`, and `rust-version = "1.80"`; excluded `assets/`, `.github/`, and `packaging/` from the crate archive (1.8 MiB → ~90 KiB).
- **Release matrix**: Added `aarch64-unknown-linux-gnu`.
- Removed baked-in search host from the `web` tool so endpoints come strictly from `webSearchUrl` / `SPAVN_WEB_SEARCH_URL`.

## 2026-11-04 — Minimalist TUI Dock, Atomic Image Chips, `/login` Hub, `subagent`, Windows & Local Q4 Optimizations

### Interface & UX (`hud.rs`, `main.rs`, `slash_commands.rs`)
- **Single-Line Dock**: Collapsed top and bottom status bars into a clean single-line dock without duplicate quota or default host clutter.
- **Atomic Image Chips (`[🖼️ file.png (KB)]`) + iTerm2 OSC 1337 Preview**: Dragged image paths collapse into atomic `[🖼️ file.png (KB)]` pills that delete in one `Backspace`/`Delete`, step cleanly with `←`/`→`, and render inline in iTerm2/WezTerm.
- **Live Queue Editing & Cancel (`↑` / `Ctrl+X`)**: Queued and steer messages preview inline above the active input while busy (`LiveSpinner`), recall back into the editor with `↑`, and cancel with `Ctrl+X` / `Delete` / `/qclear`.
- **Flicker-Free (DEC Mode 2026) Boxed Menus**: Interactive menus (`select_interactive_menu`, `interactive_select_model`) render with full box borders (`╭...╮`, `│...│`, `╰...╯`), ANSI/emoji-aware column alignment, and synchronized frame buffering.
- **`/login` · `/provider` · `/connect`**: Automatic CLI token discovery (`gh auth token`, `gcloud auth`), one-key (`o`) browser API key launcher, and local model server setup hub.

### Local LLM & Agent Core (`router.rs`, `tools.rs`, `main.rs`)
- **Local Model Sampling & XML Tool Recovery**: Removed forced `temperature: 0.2` / `max_tokens: 4096` overrides on local models; added `<function=...><parameter=...>` XML tool-call recovery, automatic indentation alignment (`reindent_replacement_lines`) in `edit`, and `preserve_thinking` (`reasoning_content` retention across the last 6 messages).
- **`subagent` Tool, macOS `sandbox-exec`, `--json` / `--version` / `/bench`**: Isolated read-only `subagent` worker, kernel-level macOS `sandbox-exec` (Seatbelt) write lock in `SAFE` mode, `-j`/`--json` output mode, `-V`/`--version`, and `/bench` decode throughput benchmark.
- **Cross-Platform (Windows + Unix)**: Added Win32 Console (`GetConsoleMode`/`SetConsoleMode`/`GetConsoleScreenBufferInfo`), `SetConsoleCtrlHandler`, `taskkill`, and Microsoft/GitHub Models (`models.inference.ai.azure.com`) + Azure OpenAI support.

## 2026-11-03 — Compact Local Prompt, Guard Hardening & Process/Write Resilience

### System Prompt (Local Models)
- `build_system_prompt(cwd, compact)`: Compact rule set when `endpoint.is_local()`, budgeted symbol map (900 chars local / 2000 chars cloud), budgeted `PROFILE.md`, and automatic system prompt rebuild on `/model`, `/local`, and `/byok`.

### Security (`guard.rs`, `tools.rs`)
- Closed/piped stdin (`EOF`) now denies approval prompts instead of implicitly approving; bare `Enter` denies.
- Inspects nested shell invocations (`bash -c`, `sh -c`, `zsh -lc`, `eval`), resolves relative paths across `cd <protected> && rm -rf x`, treats moving protected paths via `mv` as destructive, and requires approval for `curl … | sh`, `base64 -d | bash`, and dynamic command names (`$VAR args`).
- Sends `EXA_API_KEY` via the `x-api-key` header instead of query parameters.

### Resilience & Tests
- Process-group `SIGKILL` on command timeout/interrupt, 4 MiB output cap, atomic file writes (temp file + rename preserving permissions and symlinks), HTTP status retry (`408/425/429/500/502/503/504/529`) honoring `Retry-After` (≤ 30s), and `TermiosGuard` (`Drop`) raw-mode restoration.

## 2026-11-03 — Modular `markdown.rs` + `slash_commands.rs`, Native Anthropic API, PLAN/CODE Phases & Security Guard

### Modularity & Protocol Support
- **`src/markdown.rs` & `src/slash_commands.rs`**: Extracted the Markdown table/stream renderer and slash-command dispatcher out of `hud.rs` and `main.rs`; `/reload` now preserves the active session via `-s <session>`.
- **Native Anthropic Messages API (`/v1/messages`)**: Automatic `api.anthropic.com` detection (`ModelEndpoint::is_anthropic()`), `SPAVN_FORCE_ANTHROPIC=1` override, SSE `content_block_delta` (`text_delta`/`input_json_delta`/`thinking_delta`) streaming, and role-alternating `tool_use` / `tool_result` conversion.
- **PLAN / CODE Phases (`AgentPhase`)**: Tool-layer read-only enforcement in `PLAN` phase (`write`, `edit`, and `bash` return a structured `READ-ONLY PHASE` notice without touching disk), `\` keybinding toggle, `/plan` and `/code` commands, and `-P, --phase plan|code` CLI flag.
- **Path Policy & Shell Gate (`src/guard.rs`)**: Quote/escape/operator-aware shell tokenizer, three-tier `PathPolicy` (`Allow`, `Ask`, `Deny`), `Safe`/`Destructive`/`Catastrophic` shell risk classifier, `0700`/`0600` session and config file permissions, and `ureq` 3 + `rustls` HTTP streaming.
