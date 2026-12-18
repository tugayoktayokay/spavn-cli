<div align="center">

<a href="https://spavn.dev">
  <img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/banner.svg" alt="SPAVN — Native Rust Coding Agent" width="100%" />
</a>

<br/>

<p>
  <a href="https://github.com/tugayoktayokay/spavn-cli/releases/latest">
    <img src="https://img.shields.io/github/v/release/tugayoktayokay/spavn-cli?style=for-the-badge&color=7c5cff&label=Release" alt="Latest Release" />
  </a>
  <img src="https://img.shields.io/badge/Rust-1.81%2B-f97316?style=for-the-badge&logo=rust&logoColor=white" alt="Rust 1.81+" />
  <img src="https://img.shields.io/badge/TUI-Full--Screen%20TrueColor-8b5cf6?style=for-the-badge" alt="Full-Screen TrueColor TUI" />
  <img src="https://img.shields.io/badge/Startup-59ms-06b6d4?style=for-the-badge" alt="59ms Startup" />
  <a href="#development">
    <img src="https://img.shields.io/badge/Tests-719%20passing-10b981?style=for-the-badge" alt="719 Passing Tests" />
  </a>
  <img src="https://img.shields.io/badge/Platforms-macOS%20%7C%20Linux%20%7C%20Windows-334155?style=for-the-badge" alt="Platforms" />
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/License-MIT-64748b?style=for-the-badge" alt="MIT License" />
  </a>
</p>

<h3>
  The terminal-native coding agent that ships as one Rust binary — zero async runtime, 60fps TrueColor Full-Screen TUI, instant 59 ms startup.
</h3>

<p>
  <a href="#-install"><b>⚡ Quick Install</b></a>
  &nbsp;·&nbsp;
  <a href="#-full-screen-app-tui"><b>🖥️ Full-Screen TUI</b></a>
  &nbsp;·&nbsp;
  <a href="https://spavn.dev/docs/"><b>📖 Docs</b></a>
  &nbsp;·&nbsp;
  <a href="#-screenshots">Live Demos</a>
  &nbsp;·&nbsp;
  <a href="#-the-tool-surface">Tools &amp; MCP</a>
  &nbsp;·&nbsp;
  <a href="#-architecture">Architecture</a>
</p>

```bash
$ spavn "refactor the spill module, then run the suite"
```

<p align="center">
  <a href="https://spavn.dev">
    <img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/shots/spavn-live-session.gif" alt="SPAVN Live In-App Autonomous Coding Session" width="92%" />
  </a>
  <br />
  <sub><b>Real PTY capture</b> — SPAVN inspects <code>retry.py</code>, applies a surgical word-level diff via <code>edit</code>, runs <code>unittest</code> verification, and keeps the bottom dock pinned throughout streaming.</sub>
</p>

</div>

---

<div align="center">

**[Docs](https://spavn.dev/docs/)** · **[Full-Screen TUI](#-full-screen-app-tui)** · **[Screenshots](#-screenshots)** · **[Why](#-why-another-coding-agent)** · **[Harness Intelligence](#-autonomous-harness-intelligence)** · **[Install](#-install)** · **[First run](#-first-run)** · **[Tools](#-the-tool-surface)** · **[Slash commands](#-slash-commands)** · **[Security](#-permissions-and-path-policy)** · **[Architecture](#-architecture)**

</div>

---

## 📑 Table of contents

<details open>
<summary><b>Expand / collapse</b></summary>

| Section | What is inside |
| :--- | :--- |
| [🖥️ Full-Screen App TUI](#-full-screen-app-tui) | Zero-flicker 60fps compositor, single-source OMP-style footer, `Ctrl+B` telemetry sidebar, `Ctrl+K` palette, centered modals, 6 TrueColor themes |
| [🖼️ Screenshots](#-screenshots) | Live animated PTY GIFs (`read` → `edit` → `unittest`, `/` palette, `/model`, `/diff`), HUD dock, `/bench`, `/fleet` |
| [🎯 Why another coding agent](#-why-another-coding-agent) | The four bets behind the design |
| [🧠 Autonomous harness intelligence](#-autonomous-harness-intelligence) | Zero-Stop compiler gate, signature map, fuzzy self-heal edits, stale-file guard |
| [⚙️ Requirements](#-requirements) | Rust version, OS support, network |
| [⬇️ Install](#-install) | One-liner, Cargo, prebuilt, from source |
| [🚀 First run](#-first-run) | Zero-config start, local models, BYOK, Claude 5.5 |
| [🔌 Desktop bridge (not shipped yet)](#-desktop-bridge-not-shipped-yet) | Status of the headless bridge for desktop/IDE hosts |
| [🧰 The tool surface](#-the-tool-surface) | 11 builtins + anything MCP |
| [⌨️ Slash commands](#-slash-commands) | 37 entries, all aliases |
| [🔐 Permissions and path policy](#-permissions-and-path-policy) | 3 access modes, 6 gates |
| [🧠 Context and memory](#-context-and-memory) | Profile, skills, pins, audit |
| [🛠️ Configuration](#-configuration) | Every `config.json` key |
| [🌱 Environment variables](#-environment-variables) | All overrides |
| [💾 State and storage](#-state-and-storage) | What lands in `~/.spavn` |
| [🏛️ Architecture](#-architecture) | Modules, invariants, lifecycle |
| [👩‍💻 Development](#-development) | Build, test, release matrix |
| [🚑 Troubleshooting](#-troubleshooting) | Symptom → fix |
| [⚠️ Known limitations](#-known-limitations) | Stated honestly |
| [📄 License](#-license) | MIT |

</details>

---

## 🖥️ Full-Screen App TUI

SPAVN renders as a cohesive, tear-free full-screen terminal application powered by DEC synchronized output (`\x1b[?2026h/l`) and a row-level diff engine — only changed rows emit bytes, keeping streaming, scrolling, and tool cards smooth at 60fps with zero flicker.

```text
┌─ ◆ SPAVN │ spavn-cli ⎇ main *2 ─────────────────────────── gemini-4-neon-medium │ ▢ ─┐
│                                                                                       │
│   Full-width responsive transcript (edge-to-edge tables, minimal code blocks,         │
│   word-wrap with hanging indent, headless user bubbles, cached markdown rendering)    │
│                                                                                       │
│   Press Ctrl+B (or click ▢) to toggle the right Telemetry Sidebar:                    │
│     • CONTEXT progress bar + token count + live tok/s Sparkline (▁▂▃▅▇)              │
│     • TASKS live progress · SESSION metadata · Git CHANGES radar (+add -del) · KEYS   │
│                                                                                       │
│ ╭─ ❯ Mesaj yazın (or live ⚡ STEER / 📥 QUEUE intervention while streaming) ────────╮ │
│ │ ❯ Görev, /komut veya @dosya...                                                    │ │
│ ╰───────────────────────────────────────────────────────────────────────────────────╯ │
└─ AUTO · CODE │ ▸ 2/5 görev ───────── ▁▃▅▇ 143 t/s │ 113k/1M 11% │ ⇧Tab · Ctrl+K · ▢ ─┘
```

### Design highlights

| Capability | Details |
| :--- | :--- |
| **Zero-Duplication Layout** | Identity (`◆ SPAVN`, workspace, git branch, active model) stays in the fixed Top Bar; all live telemetry (`mode · phase`, tasks, throughput sparkline, context tokens/%, key hints) lives exclusively in the single-row Status Footer below the composer. |
| **Responsive Edge-to-Edge Content** | Single-column full-width transcript by default. Markdown tables expand proportionally to fill the pane width, code fences render with lightweight syntax highlighting, and wrapped lists preserve hanging indents without ever slicing words mid-word. |
| **Collapsible Telemetry Sidebar (`Ctrl+B`)** | On-demand 32-column right rail featuring a TrueColor context bar, live `tok/s` Unicode sparkline (`▁▂▃▄▅▆▇█`), active task checklist, live `git diff --numstat` changes radar, and keybinding card — pinned with absolute column anchors so wide glyphs never shift borders. |
| **Centered Floating Modals** | Sensitive command approvals (`TerminalApprover`) open a centered modal dialog with instant single-key actions (`E`/`Y` approve · `H`/`N`/`Esc` deny · `S` sovereign). `/model`, `/resume`, and `Ctrl+K` pickers float centered and restore the frame cleanly on exit. |
| **Live `STEER` / `QUEUE` Composer** | Keep typing while the agent is working: the composer border shifts color and displays `⚡ STEER` (interrupt & redirect immediately) or `📥 QUEUE` (run after the current turn), toggleable with `Tab`. |
| **Floating Toasts & Mouse Support** | Short confirmations (`Ctrl+T` compact mode, `/theme`, `/copy`) appear as 4.5s top-right floating toasts instead of cluttering the transcript. Supports SGR mouse wheel scrolling and click targets on the Top Bar (`◧/▢` sidebar toggle, scroll-to-bottom pill). |
| **6 TrueColor Themes (`/theme`)** | `obsidian` (default), `tokyo`, `catppuccin`, `vesper`, `light`, and `minimal` — with automatic ANSI-256 and `NO_COLOR` fallbacks. Prefer classic scrollback? Set `SPAVN_TUI_MODE=inline`. |

### Keyboard shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Ctrl+K` | Open Global Command Palette (fuzzy search across all commands when input is empty) |
| `Ctrl+B` | Toggle right Telemetry Sidebar (`CONTEXT`, `Sparkline`, `TASKS`, `CHANGES`, `KEYS`) |
| `Ctrl+T` | Toggle compact / expanded tool cards |
| `Shift+Tab` | Cycle access / phase mode |
| `Tab` *(while busy)* | Switch mid-turn input between `⚡ STEER` and `📥 QUEUE` |
| `PgUp` / `PgDn` / `Mouse Wheel` | Scroll transcript history (`End` or click scroll pill to jump to bottom) |
| `Ctrl+Y` | Copy last clean assistant output to clipboard |
| `Esc` | Interrupt active turn or dismiss modal / suggestion popup |

---

## 🖼️ Screenshots

> Captured directly from the compiled `spavn` binary inside a real PTY, also published at <https://spavn.dev>. Exact HUD wording moves between releases, so each capture below documents the exact workflow it demonstrates.

### 🎬 1. Live autonomous bugfix loop (animated GIF)

<img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/shots/spavn-live-session.gif" alt="SPAVN live autonomous bugfix turn: read, inline word-diff edit, and unit test verification" width="100%">

Every mutating turn runs through deterministic tool cards and a real verification gate before yielding:

| Phase in capture | What happens under the hood |
| :--- | :--- |
| **`01 · read`** | Reads targeted line spans (`retry.py`), recording the file's `SystemTime` and `FNV-1a` content digest for `FS_STALE_VERSION` protection. |
| **`02 · edit` (word-level diff)** | Applies an exact surgical replacement and renders character/word-level inline diffs directly inside the scroll region without clearing or flickering the terminal. |
| **`03 · bash` (`unittest`)** | Executes the test suite non-interactively, promoting the turn's verification depth to `Test` so completion claims are backed by green execution. |
| **`04 · Pinned HUD dock`** | Keeps active model, role, phase (`💻 CODE`), access tier, host latency, and context pressure anchored at the bottom row via DEC synchronized output (`?2026h`). |

### The test gate

A turn that edited code does not finish on a smoke check alone. SPAVN looks for the test suite of every project you touched (Go, Rust, npm/Node, Deno, Python, Swift, Elixir, Maven, Gradle, Ruby, Dart/Flutter, PHP, .NET, or any project with a `make test` target), and the answer is held back until that suite ran green after the last edit.

| Situation | What SPAVN does |
| :--- | :--- |
| No test suite in the project, only docs (`.md`, `.txt`, images) edited, or the edit was on a remote host (`m2:`) | Demands nothing. |
| Suite not run after the last edit | Nudges the model up to twice with one line first: `Run exactly: <command>`. Each touched project is demanded separately (at most 3). |
| The model ignored both nudges | SPAVN runs the suite itself through the same `bash` gate as any model command (access mode, approval prompts, `--sandbox`) and feeds the exact result back. Skipped when your prompt restricts commands ("only run X", "do not run", "çalıştırma", "sadece"). Turn off with `SPAVN_GATE_AUTORUN=0`. |
| The test went to the background (over 60 s) | Counts only once its job exits; the gate asks the model to `wait` for it. |
| The test output is piped (`pytest \| tail -5`) | Judged by the runner's own summary line, not the pipe's exit status. A red summary wins over exit 0. A cut-off summary proves nothing. |
| A test is red | The model is sent back to fix the code (never the tests). Before that, SPAVN re-runs the red command on a copy of the project as it was before the turn (`git HEAD` plus the turn's edits rolled back); failures that already failed there are reported as pre-existing and not blamed on the edit. Needs a git repository whose only uncommitted changes are the turn's own edits; otherwise no baseline is taken. Turn off with `SPAVN_GATE_BASELINE=0`. |
| The runner cannot start (`No module named pytest`) | Not a red test. The gate names the command that could not start. Plain Python projects fall back to `python3 -m unittest` when pytest is not installed. |
| Still unproven after all this | The answer carries a visible `⚠ Test suite never ran` footer. |

For a project the detection does not know, put the test command on one line in `.spavn/test-command` (lines starting with `#` are ignored) or export `SPAVN_TEST_CMD`. The gate demands exactly that command and counts running it as the suite run.

`spavn -j` prints a `gate` object (`nudges`, `autoruns`, `baselines`, `model_test_runs`, `final_green`), and `spavn-eval` sums it, so a change to the gate can be measured on the `gate-*` tasks (`-f gate`).

### 🎬 2. Interactive `/` command palette, session-scoped `/model` & inline `/diff` (animated GIF)

<img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/shots/spavn-live-menus.gif" alt="SPAVN live slash command palette, session-scoped /model switcher, and inline /diff viewer" width="100%">

Keyboard-first menus render inline without leaving your scrollback or losing input state:

| Workflow in capture | Behavior |
| :--- | :--- |
| **Live `/` palette** | Typing `/` opens instant UTF-8 fuzzy filtering across all **37 built-in commands** and aliases (`/plan`, `/code`, `/undo`, `/compact`, `/bench`, `/fleet`, `/doctor`, …). |
| **Session-scoped `/model`** | Switches between local GPUs (`llama-swap`, `llama.cpp`, Ollama) and **30 BYOK cloud providers**. Model changes stay isolated to the current terminal session, seed `~/.spavn/last_model` for the next new terminal, and write `config.json` atomically (`0600` temp + rename under lockfile). |
| **Inline `/diff`** | Renders syntax-colored working-tree diffs directly inside the TUI so every agent edit can be audited in two keystrokes before committing. |

### The status footer & sidebar, live

<img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/shots/spavn-hero-tui.png" alt="SPAVN TUI: dock, streaming answer, tool cards" width="100%">

Every surface in the Full-Screen TUI has a single source of truth with zero duplicated status labels:

| Zone | Displays | Source of truth |
| :--- | :--- | :--- |
| **Top Bar** | `◆ SPAVN`, workspace & git branch (`*dirty`), active model pill, `◧/▢` panel toggle | `cwd`, `git`, `default_model` / `/model` |
| **Status Footer** | `AUTO · CODE`, `@host`, `▸ done/total` tasks, `▁▃▅▇ t/s` sparkline, `used/max %`, key hints | session accounting & turn telemetry |
| **Telemetry Sidebar (`Ctrl+B`)** | Context progress bar, `tok/s` sparkline, task list, live `git diff` changes radar, keybindings | `USED_CONTEXT_TOKENS`, `todo`, `git diff --numstat` |
| **Floating Composer** | Multi-line input with `/` & `@` overlay popup, live `⚡ STEER` / `📥 QUEUE` border pill | interactive input & turn state |

Streaming answers render cleanly inside the viewport; tool calls collapse into **tool cards** with a one-line verdict (`✓ 312 ms`), so a 40-step session stays readable.

### `/model` — BYOK cloud plus local workstations

<img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/shots/spavn-models-fleet.png" alt="SPAVN /model picker: credit balance, local workstations, provider catalog" width="100%">

One picker for four sources, resolved in this order: **local models → BYOK credits → provider catalog → free tier**. `byokCatalog: false` drops the built-in catalog entirely and runs the list from your own `providers`.

### Global Command Palette (`Ctrl+K`), `/bench` and `/fleet`

<img src="https://raw.githubusercontent.com/tugayoktayokay/spavn-cli/main/assets/shots/spavn-bench-fleet.png" alt="SPAVN v0.3.4 Global Command Palette (Ctrl+K) centered modal" width="100%">

Press `Ctrl+K` on an empty prompt to open the centered fuzzy command palette across all built-in actions. `/bench` runs the same prompt across every candidate model and prints PASS / FAIL per tool-call format — `JSON`, `⚠️ NO TOOL CALL`, `⚠️ MALFORMED`. `/fleet` probes each host in `hosts[]` (`ssh -o ConnectTimeout=3` for remote targets) and prints reachability with round-trip latency (`🟢 ONLINE (38ms)`) plus the host's uptime line.

---

## 🎯 Why another coding agent?

Four bets, each visible in the source rather than the marketing:

| Bet | Consequence in the code |
| :--- | :--- |
| **The gates live in code, never in the prompt** | Access, phase, path, egress and MCP checks are `if` statements in `guard.rs` / `tools.rs`. A model cannot talk its way past them. |
| **No hidden network peers** | Desktop control has no built-in host. Built-in web search contacts only the providers listed under *Web / search backends*, and only when the model runs `web op=search`. `webSearchProviders` sets that list (`[]` turns it off). |
| **Blocking, no async runtime, small** | `serde`, `serde_json`, `ureq`. No tokio, no async trait soup. Startup is a binary exec, not a runtime boot. |
| **The harness is the product** | Audit chain, secret scrubbing, spill files, per-host remote exec, sub-agent isolation — features you feel on day three, not day one. |

---

## 🧠 Autonomous harness intelligence

New in **`v0.2.10`**: deterministic Rust harness layers that catch model mistakes before they hit your tree or waste turns:

| Layer | Module | How it works |
| :--- | :--- | :--- |
| **Zero-Stop & Anti-Dummy Reality Gate** | `src/turn.rs`, `src/tools/edit.rs`, `src/harness.rs` | Runs project-native checks (`cargo check --quiet`, `tsc --noEmit`, `python3 -m py_compile`, `go vet`), blocks fake build artifacts (`echo "dummy" > …`, `touch vmlinux`) and `todo!()`/`NotImplementedError` stubs in non-test files, and enforces `None < Compile < Test < Runtime` verification depth before completion claims. |
| **Signature & Arity-Aware Symbol Map** | `src/tools/search.rs` | Extracts exact function, method, struct, and type signatures with 1-based line numbers across modified files and neighboring project files, injecting `[SPAVN LIVE PROJECT SIGNATURES]` into the turn context so models never hallucinate parameter counts or return types. |
| **Fuzzy Self-Heal & Local Exact-Anchor `edit`** | `src/tools/edit.rs`, `src/tools/schema.rs` | Recovers from whitespace/indentation drift (`fuzzy_find_unique_line_block`), enforces exact `old_text`/`new_text` anchors on local GGUF/Ollama models (hiding error-prone line numbers at grammar level), and supports multi-hunk `edits[]` plus atomic cross-file `files[]` transactions. |
| **Stale-File Guard (`FS_STALE_VERSION`)** | `src/tools/edit.rs` | Records per-file `SystemTime` and 64-bit `FNV-1a` content digests on `read` and rejects `edit` / `write` calls if a file was modified externally since it was last read — preventing silent overwrites of concurrent user or formatter edits. |
| **Mutation-Aware Canonical Loop Guard** | `src/harness.rs`, `src/turn.rs` | Canonicalizes JSON tool arguments, escalates identical or repeated-path mutations (`Warn`/`Block`/`StopTurn`) without resetting write counters on self-mutation, and enforces compile/test checks after 3 consecutive blind edits to the same file. |
| **Verbatim User Message Compaction** | `src/session.rs`, `src/turn.rs` | Preserves every real user message verbatim in chronological order (`[User Messages — verbatim, chronological; later messages override earlier ones]`) across compactions so late constraints are never lost, while scaling tool-output pruning dynamically (`50%` window for local models, `25%` for cloud). |
| **Real LSP Client & Parallel Worktree Sub-Agents** | `src/tools/lsp.rs`, `src/tools/subagent.rs` | Built-in std-only LSP client (`rust-analyzer`, `typescript-language-server`, `pyright`, `gopls`, `clangd`) plus up to 8 concurrent `scout` (read-only) and `worker` sub-agents running in isolated `git worktree` checkouts with atomic `git apply`. |
| **Seamless `/provider` & `/model` Live Hub** | `src/hud/menus.rs`, `src/hud/pickers.rs` | Full UTF-8 live search across all menus, masked API key entry (`sk-p••••••••cdef`), automatic local port scanning (`11434`, `1234`, `8080`, `8000`), live `/v1/models` endpoint discovery, and inline key prompts when selecting locked models in `/model`. |
| **Transactional `/undo` Stack** | `src/tools/edit.rs` | Captures pre-mutation snapshots before every `write` and `edit`, enabling instant single-step or multi-step rollback via `/undo [N]`. |

---

## ⚙️ Requirements

| Item | Value |
| :--- | :--- |
| **Rust** | `1.80+` (`rust-version`; `LazyLock` in `state.rs` is the floor) — only to build from source |
| **Binary** | Self-contained **`5.2 MiB`** native binary (`2.4–2.7 MiB` compressed release archive); no async runtime, no interpreter, no Node |
| **OS** | macOS (arm64, x64), Linux (arm64, x64), Windows (x64, MSVC) |
| **`ripgrep`** | Required for the `search` tool; CI installs it explicitly |
| **Network** | Only to the provider endpoint **you** configure |

---

## ⬇️ Install

| Channel | Command | Updates via |
| :--- | :--- | :--- |
| **Install script** | `curl -fsSL https://spavn.dev/install.sh \| sh` | re-run it |
| **Homebrew** (macOS, Linux) | `brew install tugayoktayokay/tap/spavn` | `brew upgrade spavn` |
| **Cargo (git)** | `cargo install --git https://github.com/tugayoktayokay/spavn-cli` | re-run it |
| **crates.io** | `cargo install spavn` (pending the first publish) | `cargo install --force spavn` |
| **Archive / source** | release tarball, or `cargo build --release` | manual |

`spavn --version` answers `spavn v0.2.21 (macos/aarch64)`. `/update` (or `spavn update`) checks for
a newer tag, verifies the SHA-256 sidecar and upgrades in place for script installs, or prints the
upgrade command that matches **the channel you installed from** (`brew upgrade` for Homebrew,
`cargo install --force` for Cargo).

The crate name `spavn` is reserved and `cargo publish --dry-run` is clean; until the first publish
lands, use the git channel above — it builds the same source.

### 1️⃣ One line (macOS, Linux)

```sh
curl -fsSL https://spavn.dev/install.sh | sh
```

Lands in `$HOME/.local/bin/spavn` plus the `spvn` alias, and **executes the binary once** to prove `execve` works — a killed-on-launch download fails loudly instead of silently.

```sh
SPAVN_INSTALL_DIR=/usr/local/bin sh install.sh   # override target dir
```

### 2️⃣ Homebrew

```sh
brew install tugayoktayokay/tap/spavn
brew upgrade spavn          # later
```

The tap lives in [`tugayoktayokay/homebrew-tap`](https://github.com/tugayoktayokay/homebrew-tap). The
formula is generated, never hand-edited: `sh packaging/homebrew/sync-tap.sh <version>` re-downloads
each sidecar checksum, rewrites the formula, and commits it to the tap checkout.

### 3️⃣ Cargo

```sh
cargo install --git https://github.com/tugayoktayokay/spavn-cli   # tracks main, no release needed
cargo install spavn                                              # crates.io, once published
```

`cargo install` produces `spavn` only; the `spvn` alias comes from the install script and the formula.

### 4️⃣ Prebuilt archive

From [Releases](https://github.com/tugayoktayokay/spavn-cli/releases): `tar.gz` for the four Unix targets, `.zip` for Windows, **SHA-256 sidecar on every `v*` tag**.

```sh
gh release download --repo tugayoktayokay/spavn-cli --pattern '*x86_64-apple-darwin*'
shasum -a 256 -c ./*.sha256
```

### 5️⃣ From source

```sh
git clone https://github.com/tugayoktayokay/spavn-cli && cd spavn-cli
cargo build --release            # target/release/spavn
./install.sh --local             # stages a fresh inode, ad-hoc signs, probes, links `spvn`
```

**Never `cp` the new binary onto a running install.** Writing over the same inode leaves a stale
code signature in the macOS kernel cache and the next `execve()` is SIGKILLed (137) with no output.
`install.sh` stages a temporary file, signs it, then `mv`s it into place — that is why the last step
is the installer and not a copy.

---

## 🚀 First run

**No config needed.** `spavn` starts, shows the dock, and waits.

```sh
spavn                                   # interactive TUI
spavn "explain src/spill.rs"            # one-shot prompt
spavn --prompt "explain src/spill.rs"   # explicit, same thing
spavn --help                            # every flag, path, and env var
```

### Against a local model

```sh
# Built-in Ollama provider group (http://127.0.0.1:11434/v1) — works with zero config
spavn --model ollama:qwen2.5-coder "refactor the spill module"

# Any other OpenAI-compatible server: point local discovery at its /v1 root once
#   LM Studio     http://localhost:1234/v1
#   llama.cpp     http://localhost:8080/v1
# then set SPAVN_LOCAL_BASE_URL / SPAVN_LOCAL_MODELS_URL, or edit providers in config.json
```

Every flag: `-m/--model`, `-a/--access`, `-P/--phase`, `-H/--host`, `-s/--session`, `-c/--continue`, `-r/--resume`, `-i/--interactive`, `-p/--prompt`, `-t/--think`, `-q/--quiet`, `-j/--json`, `-V/--version`, `-h/--help`.

### Against a cloud provider (BYOK)

Run `/provider` inside the TUI (aliases `/login`, `/byok`, `/keys`, `/connect`) or select any locked provider directly in `/model` — SPAVN prompts for your API key with real-time masking (`sk-p••••••••cdef`), saves it to `~/.spavn/secrets.env` (`0600`), and auto-discovers live models via `/v1/models`. Keys are never written to `config.json`. Any OpenAI-compatible endpoint, Anthropic (`claude-opus-5-5`, `claude-sonnet-5-5`), Gemini, OpenRouter, custom gateway, or local GPU server (`11434`, `1234`, `8080`, `8000`) works out of the box with zero middleman markup.

---

## 📏 Measuring the harness

`spavn-eval` runs the agent against the tasks in `evals/tasks/` and prints a pass rate. Each task is a small repo with a failing test; the agent gets a prompt, then the task's `verify` command decides pass or fail from the files on disk.

```bash
cargo build --release --features eval
./target/release/spavn-eval --list                       # show the tasks
./target/release/spavn-eval -m local -o runs/local.jsonl # run all with one model
./target/release/spavn-eval -n 3 -o runs/a.jsonl         # 3 attempts per task, per-task pass rate
./target/release/spavn-eval -f refactor -T 300           # only tasks tagged or named "refactor"
```

Compare two models, or one model before and after a harness change, by running both with `-o` and diffing the JSONL files. A task whose `verify` already passes before the agent starts is reported as `broken-fixture` and left out of the rate. `-f` matches a substring of the task name or tag, so `-f x-` also picks `bugfix-…`. Add a task by creating `evals/tasks/<name>/task.json` and a `repo/` folder.

**Recorded baseline (`26/26` tasks):**

| Subset | Scope | Result |
| :--- | :--- | :--- |
| Core 10 (`bugfix-*`, `feature-*`, `refactor-*`, `rename-*`) | Python multi-file fixes, LRU cache, CLI flag, parser edge cases | **10 / 10** (`~6s` / task on `claude-sonnet-5-5-medium`) |
| Hard 6 (`hard-*`) | Semver spec, toposort cycle, 5-site keyword migration, atomic rollback, `O(n²)` → `O(n)`, mutant-killing tests | **6 / 6** (`claude-sonnet-5-5-medium`) |
| Extended 10 (`x-*`, 3 repeats) | JS (`node --test`), Rust (`cargo test`), failure-log triage, 60-function file edit, non-ASCII report | **30 / 30** across 3 repeats (`26 / 26` suite total) |

## 🔌 Desktop bridge

`spavn --bridge <unix-socket>` runs the CLI as a headless child of a desktop/IDE host over the NDJSON protocol in `spavn-desktop/docs/PROTOCOL.md` (v1). The host owns the socket and the token (`SPAVN_BRIDGE_TOKEN` or `<socket dir>/bridge.env`).

- **Streamed today**: `session.ready`, `turn.started`, `thinking.delta`, `message.delta`, `message.final`, `tool.started`, `tool.finished`, `usage`, `approval.request` / `approval.resolved`, `error`, `turn.finished` (with `steps`), `bridge.closed`.
- **Not yet streamed**: incremental mid-tool `tool.output` chunks.
- Requests (`state.get`, `approval.answer`, `prompt.steer`, `turn.interrupt`) are answered while a turn runs. Unix only.

---

## 🧰 The tool surface

Thirteen builtins, each a hard-coded contract in `tool_definitions()`, plus MCP tools.

| Tool | Purpose | Gate |
| :--- | :--- | :--- |
| 📖 `read` | File, dir, SQLite, PDF, image; disjoint ranges (`src/x.rs:97-112,1066-1076`), mtime snapshot | path policy |
| ✏️ `edit` | Fuzzy self-heal `old_text` → `new_text`, auto line-window expansion, multi-hunk `edits[]`, cross-file atomic `files[]`, stale-file guard | write gate |
| 📝 `write` | Create/overwrite with stale-file guard (`FS_STALE_VERSION`); `<host>:/path` for remote | write gate |
| 💻 `bash` | Local or remote; `cwd`, `timeout_sec`, `background` (PID + log path) | command classifier |
| 🔎 `search` | Regex content search via ripgrep | path policy |
| 🗂️ `glob` | File listing; skips `node_modules`/`target`/`.git` unless `hidden` | path policy |
| 🧠 `memory` | Recall/record decisions; `~/.spavn` or an external binary | read-only tier |
| 📚 `skill` | Load domain instructions from `~/.spavn/skills`, `~/.claude/skills` | read-only tier |
| 🌐 `web` | Search (ordered keyless + API provider chain with fallback) or fetch as Markdown; redirects re-validated per hop | egress classifier |
| 🐝 `subagent` | Up to 8 concurrent `scout` (read-only) or `worker` (isolated `git worktree` + atomic `git apply`) sub-agents | phase & access gate |
| 🧭 `lsp` | Real LSP client (`definition`, `references`, `hover`, `symbols`, `diagnostics`, `implementation`, `type_definition`, `workspace_symbol`) + generic MCP client | read-only / MCP gate |
| 🌳 `ast_grep` | Structural search / codemod through the optional `ast-grep` binary; `apply=false` previews, a rewrite is undoable and feeds the verification gate | write gate (as `edit`) |
| ❓ `ask` | Clarifying question with options; returns `default` when nobody can answer (headless, bridge, sub-agent) | — |

**First-class MCP tools.** At startup each `mcpServers` entry is probed in parallel (≤5 s) and its tools join the schema as `mcp__<server>__<tool>` with their real input schema. A server with more than 24 tools (or past 48 in total) stays behind `lsp op='mcp'` so one large server cannot flood every request. Mutating MCP tools are dropped from the PLAN schema and refused at call time.

<details>
<summary><b>🔌 MCP servers — the extension path</b></summary>

**There is no builtin desktop-control tool and no hardcoded path to one.** Anything with an MCP server is wired in through `mcpServers` and reached through the `lsp` tool — the catalog is read from your config, so nothing assumes a particular vendor or install path.

```jsonc
// ~/.spavn/config.json
{
  "mcpServers": {
    "desktop": { "command": "open-computer-use", "args": ["mcp"], "readOnly": false }
  }
}
```

```jsonc
// The model reaches it through the generic MCP call
{ "op": "mcp", "server": "desktop", "tool": "click", "arguments": { "x": 640, "y": 320 } }
```

Every configured server name is listed in the `lsp` tool description, so the model finds them without a second prompt. Servers not in `mcpServers` are unreachable. `readOnly: true` marks a server as side-effect free; without it, calls pass the mutation gate. In `PLAN` phase, a mutating MCP call is refused outright — no approval prompt, no override.

Streamable-HTTP servers use `url` instead of `command`. Stdio servers get a scrubbed environment: only what `env` declares survives, nothing is inherited implicitly.

</details>

---

## ⌨️ Slash commands

37 entries, all with aliases. `/help` prints the same set in-TUI; `/` opens the menu.
<details open>
<summary><b>📋 Full listing</b></summary>

| Command | Aliases | Effect |
| :--- | :--- | :--- |
| `/model` | `/m`, `/models`, `/local` | Model picker: local → BYOK → catalog → free (applies to the current session only; resumed sessions keep their own model) |
| `/default` | `/model default` | Pin the active model as `default_model` for new sessions |
| `/byok` | `/b`, `/keys`, `/login`, `/provider`, `/providers`, `/connect`, `/auth` | Key setup, balance, provider login |
| `/bench` | — | Tournament across candidate models |
| `/fleet` | `/f` | Host panel with latency probes |
| `/quota` | `/q` | Quota badge / pool from configured scripts |
| `/host` | `/h` | Target host selection |
| `/access` | `/a` | `safe` 🔒 / `auto` ⚡ / `sovereign` 🔥 |
| `/plan` | — | Lock to read-only design phase |
| `/code` | `/act` | Unlock writes |
| `/role` | — | `auto`, `coder`, `research`, `reviewer`, `security`, `test`, `docs`, `refactor` |
| `/think` | — | Toggle reasoning stream |
| `/theme` | — | Switch TrueColor TUI theme (`obsidian`, `tokyo`, `catppuccin`, `vesper`, `light`, `minimal`) |
| `/recap` | — | Idle recap summary; `on` / `off` / `toggle` |
| `/todo` | `/tasks` | Live task list; interactive ↑/↓ picker on `/todo done`, `clear` |
| `/queue` | `/qlist`, `/qedit` | Inspect / edit queued prompts |
| `/queue clear` | `/qclear`, `/queue cancel`, `/qcancel` | Drop queue and steers |
| `/queue pop` | `/qpop` | Pop last queued prompt |
| `/new` | `/n` | Fresh session |
| `/resume` | `/sessions` | Session picker |
| `/fork` | — | Branch the current session |
| `/compact` | `/c` | Compact context |
| `/clear` | — | Clear the transcript |
| `/reload` | `/r`, `/reload bin`, `/rb` | Rebuild + re-exec, session preserved |
| `/update` | `/upgrade`, `/upd` | Verify and install a newer release in place (or print the channel command) |
| `/exit` | `/quit`, `/x`, `:q`, `:wq`, `q!`, `exit`, `quit` | Leave |
| `/stop` | `/cancel` | Interrupt a running turn |
| `/diff` | `/d` | Working-tree diff |
| `/copy` | — | List copyable output regions; `/copy <number>` copies one to the clipboard |
| `/jobs` | `/ps` | Background `bash` jobs started by the agent |
| `/commit` | `/cm` | Commit helper |
| `/undo` | `/u` | Transactional rollback of the last `N` file edits/writes (`/undo [N]`) |
| `/janitor` | `/j` | Dead code / stray artifact sweep |
| `/audit` | — | HMAC-chained action log, filterable by file |
| `/blame` | — | Attribution for a path |
| `/pin` | `/p`, `/pins` | Context pins: add/list/remove |
| `/goal` | `/g`, `/goals` | Session goals |
| `/wiki` | `/w` | Project wiki view |
| `/skill` | `/s`, `/skills` | Skill discovery and listing |
| `/lang` | `/language`, `/dil`, `/en`, `/tr` | UI language |
| `/help` | — | This list |

</details>

---

## 🔐 Permissions and path policy

### Access modes

| Mode | Behaviour |
| :--- | :--- |
| 🔒 **`safe`** | Every tool call asks for confirmation. |
| ⚡ **`auto`** | Read-only calls run freely; mutations and non-trivial shell commands ask. |
| 🔥 **`sovereign`** | Nothing asks — except the categories listed below, which still prompt. |

`sovereign` is **not** a licence to exfiltrate. Path policy, egress classification and MCP read-only checks stay active in every mode.

### The six gates

```mermaid
flowchart LR
    M["🧠 Model<br/>tool call"] --> A{"1 · Access<br/>mode"}
    A -->|allow| P{"2 · Phase<br/>plan / code"}
    A -->|ask| U["👤 Approval"]
    U -->|deny| X["⛔ refused"]
    U -->|allow| P
    P -->|read-only ok| PA{"3 · Path<br/>policy"}
    P -->|write in PLAN| X
    PA -->|allow| E{"4 · Egress<br/>classifier"}
    E -->|allow| MC{"5 · MCP<br/>readOnly"}
    MC -->|allow| EX["⚙️ Execute<br/>(local or ssh)"]
    EX --> AU["📜 6 · Audit<br/>HMAC chain"]
    AU --> R["✅ Result"]
```

| # | Gate | Where | Refuses |
| :--- | :--- | :--- | :--- |
| 1 | **Access** | `guard.rs` | mode below the call's risk class |
| 2 | **Phase** | `tools.rs` | `write`/`edit`/`bash`, mutating MCP calls in `PLAN` |
| 3 | **Path** | `guard.rs` | `protected_paths`, secret material (`secrets.env`), outside `allowed_paths` |
| 4 | **Egress** | `guard.rs` | private/loopback/link-local targets, re-checked on **every redirect hop** |
| 5 | **MCP** | `tools.rs` | mutating MCP call without `readOnly: true` |
| 6 | **Audit** | `spavn_engine.rs` | nothing — it records, chained by HMAC |

> Approval prompts are answered by a real TTY only. Under a non-interactive shell there is no one to ask, so the answer is **deny**.

---

## 🧠 Context and memory

Three layers, increasing specificity:

```mermaid
flowchart TD
    ROOT["AGENTS.md<br/>repo-wide rules"] --> PROFILE["~/.spavn/PROFILE.md<br/>identity, address form, tone"]
    PROFILE --> SKILLS["~/.spavn/skills/*<br/>on-demand domain instructions"]
    SKILLS --> PINS["context pins<br/>per-project, live"]
    PINS --> SESS["session transcript"]
```

| Layer | Location | Loaded |
| :--- | :--- | :--- |
| Repo rules | `AGENTS.md` in `cwd` | always |
| Profile | `~/.spavn/PROFILE.md` | always; also written back by `memory` |
| Skills | `~/.spavn/skills`, `~/.claude/skills` | on demand via `skill` |
| Pins | per project slug | always, until removed with `/pin` |
| Wiki | `~/.spavn` | on `/wiki` |

`memory` can delegate to an external recall binary (`memory_recall_bin` / `memory_remember_bin`) instead of the local store — the store is the default, not the only path.

---

## 🛠️ Configuration

**All keys optional. Absent file = working defaults.**

```jsonc
// ~/.spavn/config.json
{
  "default_model": "sonnet",
  "busy_input_mode": "queue",        // "steer" | "queue"
  "language": "en",
  "agentName": "Neo",              // optional: rename the agent in its system prompt
  "byokCatalog": true,
  "updateCheck": true,              // one background release check per interval
  "updateCheckIntervalHours": 24,
  "providers": [
    { "id": "my-gw", "title": "My gateway", "base_url": "https://gw.example.test/v1",
      "api_key_env": "MY_GW_KEY", "models": [] }
  ],
  "mcpServers": {
    "memory":  { "command": "noospire-memory", "args": ["--stdio"], "readOnly": true },
    "desktop": { "command": "open-computer-use", "args": ["mcp"], "readOnly": false }
  },
  "hosts": [
    { "key": "buildbox", "ssh_target": "deploy@10.0.0.5", "badge": "BB", "sensitive": true }
  ]
}
```

<details open>
<summary><b>⚙️ General</b></summary>

| Key | Meaning |
| :--- | :--- |
| `default_model` | Model key used at startup. |
| `fallback_cloud_model` | Used when the primary is unreachable. |
| `busy_input_mode` | `steer` interrupts mid-turn; `queue` defers to the next turn. |
| `language` | `tr` \| `en` UI language. Default `en` (falls back to `tr` on `tr_*` locales; `SPAVN_LANG` overrides). |
| `agentName` | Optional display name the agent uses for itself in the `# Identity & Role` line of the system prompt (e.g. `"Neo"`). Unset keeps the built-in `SPAVN` name; blank values are ignored. Nothing else changes — same binary, same tools, same branding elsewhere. |
| `byokCatalog` | `true` (default) merges the built-in provider catalog alongside `providers`. `false` runs the list entirely from config. |
| `updateCheck` | `true` (default) runs one background release check per `updateCheckIntervalHours`. |
| `updateCheckIntervalHours` | Hours between checks, minimum `1`; default `24`. |
| `updateCheckUrl` | Release endpoint answering with `tag_name`. Unset derives it from the packaged GitHub repo; empty disables the check. |

</details>

<details>
<summary><b>🌐 Web / search backends</b></summary>

`web op=search` needs no API key and no setup. It starts with public keyless search APIs: Parallel's public MCP, Exa's public MCP, then Firecrawl's keyless search. Next come a configured SearXNG instance and the HTML scrapers (DuckDuckGo → Yahoo → Brave's results page). Setting `TAVILY_API_KEY` or `BRAVE_API_KEY` puts that API at the front of the chain. Setting `EXA_API_KEY` or `FIRECRAWL_API_KEY` makes that provider use its authenticated API, which has higher rate limits. A provider that errors, is rate-limited or returns nothing passes the query to the next one, and the result names every provider that failed before it (`[fallback] exa answered after: parallel: HTTP 429 (rate limited)`). The tool also takes `limit` (default 8, max 20) and `recency` (`day`/`week`/`month`/`year`).

| Key | Meaning |
| :--- | :--- |
| `webSearchProviders` | Provider order, e.g. `["searxng", "duckduckgo"]`. Names: `tavily`, `brave`, `parallel`, `exa`, `firecrawl`, `searxng`, `duckduckgo`, `yahoo`, `brave-web`. Unset uses the default chain; `[]` turns built-in search off. |
| `searxngUrl` | Your SearXNG instance (JSON output must be enabled in its config). LAN/loopback addresses are allowed. |
| `webSearchServer` / `webSearchTool` | Send search to that `mcpServers` entry first; an empty answer falls back to the built-in chain. |
| `webFetchTool` | Tool used for page fetch on `webSearchServer`; unset keeps the built-in fetch path. |
| `webSearchUrl` | HTTP MCP endpoint, tried before the built-in chain. |
| `webSearchHttpTool` / `webFetchHttpTool` | Tool names your endpoint serves, if they differ. |
| `webSearchApiKeyHeader` / `webSearchApiKeyEnv` | Header and env var carrying the endpoint's key (`x-api-key` is only the fallback header name). |
| `digestModel` | Model key (e.g. `local:raon-1-mini`) that compresses a fetched page before the turn model sees it. Off when unset. A page ≥ 24 K chars is summarized to ≤ 6 K chars against the current request; anything shorter, or any summarizer failure, keeps the raw page. |

> Keyless search sends the query to third-party services: Parallel, Exa, Firecrawl, DuckDuckGo, Yahoo and Brave. To keep queries off them, use `"webSearchProviders": ["searxng"]` with your own instance, or `[]` to turn search off.

Fetched pages are cut at 10,000 characters for a cloud model — every extra token there is billed. A local model whose window is at least 128 K instead receives up to `window / 8` characters (32 K for a 262 K model, capped at 48 K), so a manual page or a full changelog arrives whole instead of as a fragment the model then has to guess around.

</details>

<details>
<summary><b>💻 Local discovery and paths</b></summary>

| Key | Meaning |
| :--- | :--- |
| `local_discovery_url` | OpenAI-compatible `/v1` URL probed for local models. |
| `local_base_url` | Pins the base URL for `local` / `local:<id>` keys. |
| `protected_paths` / `allowed_paths` | Path policy inputs, `~` expanded. |
| `quota_quick_script` / `quota_full_script` | Commands whose output becomes the quota badge / picker pool. |
| `memory_recall_bin` / `memory_remember_bin` | External recall bridge instead of the local store. |

</details>

<details>
<summary><b>🔌 Remote hosts</b></summary>

| Key | Meaning |
| :--- | :--- |
| `hosts[].key` | Alias used as `host` in tool calls. |
| `hosts[].ssh_target` | `ssh` destination; `local` means "never remote". |
| `hosts[].sensitive` | Require approval in `auto` mode; remote hosts are sensitive even without the flag. |

`read`, `write`, `bash`, `glob` and `search` all accept `<host>:/path`, so an investigation can span machines in one session.

</details>

<details>
<summary><b>🧩 MCP servers</b></summary>

| Key | Meaning |
| :--- | :--- |
| `mcpServers[].command` / `args` | Stdio server; `~` expanded, environment scrubbed. |
| `mcpServers[].env` | The **only** variables the child inherits. |
| `mcpServers[].url` | Streamable-HTTP server instead of a subprocess. |
| `mcpServers[].readOnly` | Claims no side effects; without it, calls pass the mutation gate. |

</details>

---

## 🌱 Environment variables

| Variable | Effect |
| :--- | :--- |
| `SPAVN_MODEL` | Default model key. |
| `SPAVN_TUI_MODE` | `fullscreen` (default) or `inline` / `classic` to disable the alternate-screen compositor. |
| `SPAVN_THEME` | TrueColor palette (`obsidian`, `tokyo`, `catppuccin`, `vesper`, `light`, `minimal`). |
| `SPAVN_LANG` | Initial UI language (`tr` / `en`). |
| `SPAVN_HOME` | Config/state root instead of `~/.spavn`. |
| `SPAVN_SHELL` | Shell used for `bash` tool invocations. |
| `SPAVN_SANDBOX` | `1` = `--sandbox`. |
| `SPAVN_WARN_COST`, `SPAVN_MAX_COST` | Same as `--warn-cost` / `--max-cost` (USD). |
| `SPAVN_BRIDGE_TOKEN` | Handshake token for `--bridge`. |
| `SPAVN_BASE_URL`, `SPAVN_API_KEY` | Fallback endpoint when no provider resolves. |
| `SPAVN_FORCE_ANTHROPIC` | Force the Anthropic wire format. |
| `SPAVN_INSTALL_DIR` | Installer target (default `$HOME/.local/bin`). |
| `SPAVN_LOCAL_MODELS_URL`, `SPAVN_LOCAL_BASE_URL` | Override local discovery / local base URL. |
| `SPAVN_WEB_SEARCH_URL` | HTTP MCP endpoint for `web`, when `webSearchUrl` is unset. |
| `TAVILY_API_KEY`, `BRAVE_API_KEY` | Put that API at the front of the `web` search chain. |
| `EXA_API_KEY`, `FIRECRAWL_API_KEY` | Make Exa / Firecrawl use their authenticated API instead of the keyless one (higher rate limits). |
| `SPAVN_SEARXNG_URL` | SearXNG instance, when `searxngUrl` is unset. |
| `SPAVN_UPDATE_CHECK` | `0` / `false` / `off` disables the release check for this run. |
| `SPAVN_TEST_CMD` | The project's test command; the test gate demands exactly this. A project can also declare it in `.spavn/test-command`. |
| `SPAVN_GATE_AUTORUN` | `0` / `false` / `off`: the test gate never runs the suite itself after the model ignored it. |
| `SPAVN_GATE_BASELINE` | `0` / `false` / `off`: the test gate never re-runs a red test on the pre-edit tree. |
| `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `GROQ_API_KEY`, `DEEPSEEK_API_KEY`, `XAI_API_KEY`, `OPENROUTER_API_KEY` | Provider credentials. |

---

## 💾 State and storage

Everything lives under `~/.spavn` (or `SPAVN_HOME`), mode `0700`:

```
~/.spavn/
├── config.json         providers, paths, MCP servers
├── last_model          most recently selected session model (seeds new terminals)
├── secrets.env         BYOK keys (0600); flagged as secret material by the path policy
├── PROFILE.md          user profile injected into the system prompt
├── sessions/           transcripts, one file per session (+ .model sidecar)
├── skills/             on-demand domain instructions
├── tool-output/        spilled tool output, kept 7 days (256 MB cap)
└── audit.key           HMAC key for the audit chain
```

Oversized tool output is **never** silently truncated. It spills to `tool-output/`, capped at 8 MiB per file, `0600`, retained for 7 days under a 256 MB directory cap.

---

## 🏛️ Architecture

### Modules

```
src/
├── main.rs            CLI parsing, first-run setup, headless prompt and TUI entry point
├── turn.rs            agentic turn loop: streaming, tool batches, compaction, repeat-tool breaker
├── lib.rs             module wiring
├── bin/
│   └── spavn_eval.rs  `spavn-eval`: runs the agent on a task directory and reports a pass rate
├── config.rs          config load/save (atomic, locked), provider catalog, ~/.spavn layout
├── guard.rs           access modes, path policy, shell risk & egress classification
├── approval.rs        the seam the access gate asks its question through
├── harness.rs         orchestration constants and the pure decision logic behind the turn loop
├── http.rs            blocking HTTP on ureq, no async runtime
├── router/
│   ├── mod.rs         provider/model resolution, quota & fallback routing
│   ├── openai.rs      OpenAI-compatible streaming and tool-call dialect parsing
│   ├── anthropic.rs   Anthropic Messages streaming
│   └── vision.rs      dragged / pasted image handling
├── tools/
│   ├── mod.rs         tool dispatch
│   ├── schema.rs      turn-aware tool schema generation
│   ├── read.rs        file reads and `path:N-M` line-range selectors
│   ├── edit.rs        fuzzy self-heal edit, stale-file guard (FS_STALE_VERSION), undo
│   ├── search.rs      ripgrep search with a semantic fallback
│   ├── shell.rs       local/remote bash, background jobs
│   ├── lsp.rs         LSP client (Content-Length framed JSON-RPC)
│   ├── mcp_subagent.rs  stdio MCP exchange
│   ├── subagent.rs    bounded sub-agents, git-worktree isolation for workers
│   ├── web.rs         `web` tool over a configured MCP backend
│   └── web_search.rs  built-in web search provider chain with fallback
├── hud/
│   ├── mod.rs         shared HUD state: context usage, idle recap, completion popup
│   ├── dock.rs        live status dock & context pressure bar
│   ├── input.rs       line editor, queue/steer handling
│   ├── keys.rs        key decoding
│   ├── menus.rs       interactive ↑/↓ menu engine
│   ├── pickers.rs     /model, /byok, /resume, /todo done pickers
│   ├── cards.rs       welcome header, update notice, quota line
│   ├── toolcard.rs    inline tool result cards
│   ├── edit.rs        buffer-editing primitives for the dock prompt editor
│   └── title.rs       terminal window title (OSC 0)
├── session.rs         JSONL sessions, fork/resume, compaction, per-session model
├── session_title.rs   auto session title
├── slash_commands.rs  command dispatch + /help
├── bridge.rs          desktop bridge transport (Unix only; started by --bridge)
├── events.rs          structured turn events for the bridge
├── update.rs          release check and in-place upgrade
├── clipboard.rs       clipboard write via the platform CLI tool
├── memory.rs          recall/remember bridge & repo map builder
├── skills.rs          skill discovery and injection
├── spill.rs           oversized-output spill files
├── markdown.rs        streaming Markdown renderer
├── ansi.rs            ANSI geometry and escape handling
├── state.rs           global runtime state
└── spavn_engine.rs    audit chain, secret scrubbing, janitor, goals, pins, wiki
```

### Request lifecycle

```mermaid
sequenceDiagram
    participant U as User
    participant H as HUD
    participant R as Router
    participant M as Model
    participant G as Guard
    participant T as Tools

    U->>H: prompt
    H->>R: resolve model + endpoint
    R->>G: classify egress, scrub secrets
    G->>M: POST /v1 (streaming)
    M-->>H: tokens stream into transcript
    M->>G: tool call
    G->>G: access → phase → path → egress → MCP
    alt allowed
        G->>T: execute (local or ssh)
        T-->>G: output (spilled if > cap)
        G->>G: audit chain HMAC
        G-->>M: tool result
    else refused
        G-->>M: explicit refusal + reason
    end
    M-->>H: final answer
    H-->>U: rendered Markdown + tool cards
```

### Two invariants

1. **Gates are enforced in code, never only in the prompt.** Every gate above is a branch in Rust. Prompt text can ask; only `guard.rs` can permit.
2. **No implicit peers.** The binary talks to the endpoint you configured and to processes you named. Search has no default host; desktop control has no default path.

---

## 👩‍💻 Development

```sh
cargo build --release
cargo test --all-targets --all-features   # 360 lib + 13 bin + 8 integration; 3 live-server tests #[ignore]
cargo clippy --all-targets --all-features # clean, zero warnings
cargo fmt --check
```

Current status on `main`:

| Check | Result |
| :--- | :--- |
| `cargo check --all-targets --all-features` | ✅ ok |
| `cargo clippy --all-targets --all-features` | ✅ 0 warnings |
| `cargo test --lib` | ✅ 360 passed, 0 failed, 3 ignored |
| `cargo test --bins --tests` | ✅ 21 passed |

The single ignored test (`real_open_computer_use_lists_tools`) needs a live MCP server from your own config; run it with `cargo test -- --ignored`.

### Release matrix

| Target | Archive |
| :--- | :--- |
| `aarch64-apple-darwin` | `tar.gz` |
| `x86_64-apple-darwin` | `tar.gz` |
| `x86_64-unknown-linux-gnu` | `tar.gz` |
| `aarch64-unknown-linux-gnu` | `tar.gz` |
| `x86_64-pc-windows-msvc` | `zip` |

Every `v*` tag publishes the archives plus SHA-256 sidecars, and the same tag is the source for the
crates.io publish (`cargo publish`) and the Homebrew formula (`packaging/homebrew/Formula/spavn.rb`).
Nothing is rebuilt per channel: one tag, three distribution paths.

### Design constraints for contributions

- No new runtime dependencies without a strong reason; **no async runtime**.
- Every gate (access, phase, path, egress, MCP) is enforced in code, never only in the prompt.
- New behavior needs a test that fails before the change.
- Nothing vendor-specific gets baked into the binary. If it can be a config key, it is a config key.

---

## 🚑 Troubleshooting

| Symptom | Cause | Fix |
| :--- | :--- | :--- |
| `web` search says "every provider failed" | Every keyless provider is rate-limiting this IP | Set an API key (`EXA_API_KEY`, `FIRECRAWL_API_KEY`, `BRAVE_API_KEY`, `TAVILY_API_KEY`) or `searxngUrl` |
| `search` tool errors | `ripgrep` missing | `brew install ripgrep` / `apt install ripgrep` |
| Approval prompt never appears | No TTY (pipe, CI, `script`) | Run interactively, or use `safe`/`auto` with a TTY |
| Installer refuses the binary | Killed on `execve` (quarantine, arch mismatch) | `cp` it to `/tmp` and run `--version` there |
| `spavn` dies instantly with `[1] killed` (137) after you copied a new build over it | `cp` reused the inode, so the kernel still holds the old signature | `./install.sh --local` (fresh inode + ad-hoc sign), never `cp` onto the installed path |
| `PLAN` phase blocks a write | Phase is locked read-only | `/code` |
| Model emits `⚠️ NO TOOL CALL` | Model can't hold the tool format | `/bench` it, pick another |
| Remote host shows 🔴 | `ssh` target unreachable | `/host`, then check `ssh_target` |

---

## ⚠️ Known limitations

- **No async runtime.** The HUD render loop is synchronous; the only threads are the pipe drainer that keeps big tool output from blocking the child, the background-job waiter, and bounded subagent fan-out. A long tool call still blocks the render loop.
- **`sovereign` still prompts** for the categories it names — deliberate, see [gates](#the-six-gates).
- **Windows** ships as a build target but is the least exercised path.
- **No `cargo deny` in CI.** The dependency tree is three direct crates deep on purpose, so the audit surface stays small by construction rather than by tooling.
- **MCP is client-only.** Servers are consumed, not served.
- **`--sandbox` needs an OS sandbox.** macOS `sandbox-exec` or Linux `bwrap`; without one, `bash` refuses to run rather than run unconfined. It confines `bash` and `py`/`js` scripts only — `lsp`, the verification gate and MCP servers run unsandboxed.
- **Cost limits are estimates.** `--warn-cost` / `--max-cost` price tokens from a built-in per-model table (cache tokens at full input price), so they over-count rather than under-count. `--max-cost` is checked before each request; the request that crosses it still completes.
- **`/bench` costs tokens.** It runs a real prompt per candidate model.

---

## 🔗 Related repositories

| Repo | What lives there |
| :--- | :--- |
| [`spavn-cli`](https://github.com/tugayoktayokay/spavn-cli) | This repo — the agent binary, its HUD, tools and policy |
| [`spavn-desktop`](https://github.com/tugayoktayokay/spavn-desktop) | Tauri 2 desktop shell and the app-shell design surface; drives this binary, re-implements none of it |

---

## 📄 License

MIT — see [LICENSE](LICENSE).

Direct dependencies are `serde`, `serde_json` and `ureq`; run `cargo tree` for the exact transitive set on your toolchain.

<div align="center">

**[⬆ back to top](#-spavn-cli)**

Built for terminals that stay open all day.

</div>
