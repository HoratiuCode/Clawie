<img src="./clawiev2.png" alt="Clawie" width="220" />

# Clawie by Jame

**Current version: 0.2.0**

Clawie is a packaged workspace that keeps both sides of the project together:

- `rust-clawie` (main CLI/runtime side)
- `python-clawie` (Python mirror/workspace side)

This repository exists so the full project is shareable and runnable from one folder.

## Key Features & Recent Updates

### Terminal workspace

The full-screen terminal interface has clickable session tabs, a workspace
sidebar, and a theme picker with Clawie, Chrome, Classic, Clawie Red, Ocean,
Mint, and Lavender styles. Theme choices are saved for the next launch. The
sidebar can open the workspace folder, and visible file paths can be clicked
to reveal them. Prompt suggestions appear as you type; press the right arrow
to accept one. Use `/version` or `clawie --version` to check the running build.

### 1. Interactive Setup Wizard
Configure your environment variables, provider, model, API key, and base URL interactively:
```bash
./clawie setup
```
Settings are persisted in `settings.json` under the Clawie config directory.

### 2. Lazy Senior Dev Mode (Lean Mode)
Clawie enforces a **Lean Ladder** to prevent over-engineering:
1. *Does this need to exist?*
2. *Is it already in this codebase?*
3. *Does stdlib do it?*
4. *Does a native platform feature cover it?*
5. *Does an installed dependency solve it?*
6. *Can it be one line?*
7. *Only then write the minimum code.*

Manage this mode directly inside the REPL session:
- `/lean [lite|full|ultra|off]`: Switch or view the active lean mode (default is `full`).
- `/lean-review`: Review current diff for over-engineering.
- `/lean-audit`: Scan repository for over-engineering.
- `/lean-debt`: Harvest `clawie:` simplification comments into a ledger.
- `/lean-gain`: Show benchmark impact metrics.
- `/lean-help`: Print command reference.

### 3. Repository Mapping
Use the `/map` (or `/repo-map`) command in the REPL to generate a ranked map of the repository's files and extracted symbols, helping navigate large codebases.

### 4. Git Integration
Manage commits directly from the REPL:
- `/commit`: Preflight checks changes, generates a commit message, and commits them.
- `/undo`: Undoes the last commit (soft reset, keeping changes).

### 4.1 Multi-Agent Team Workflow
Coordinate parallel coding safely from the terminal with `/team`:
- `/team spawn <name> <task>` creates an isolated Git worktree and branch.
- `/team assign <name> <file[,file...]>` reserves files to prevent overlapping edits.
- `/team run <name>` starts the agent in its assigned worktree after ownership is set.
- `/team context <task>` provides lazy, task-scoped file context without indexing the full repository.
- `/team ready <name>` runs quality gates and adds the branch to the merge queue.
- `/team merge <name>` merges one reviewed agent branch at a time.

### 5. Workspace RAG Service (`claw-rag-service`)
SQLite-backed vector indexing service for semantic repository searches:
- **Ingest files**: `cargo run -p claw-rag-service -- ingest --workspace .`
- **Serve API & UI**: `cargo run -p claw-rag-service -- serve`

### 6. Web UI Visual Upgrades
Advanced graphical interface features for the local Clawie Web UI:
- **WebSocket Live Log Streaming**: Dynamic real-time execution log streams. Rather than pulling static snapshots, the UI connects to a background socket (`/ws-log`) to monitor process events as they happen.
- **Side-by-Side Visual Diffing**: Compare original files vs agent improvements or current edits. Clicking "Show Diff" provides visual red/green deletions/additions side-by-side with automatic layout alignment.

<img src="./web_ui_overview.png" alt="Clawie Web UI Overview" width="700" />

### 7. Automated Parity Pipelines
Checks sync and parity between the Rust codebase and Python mirrors:
- **Sync Auditor CLI**: `./scripts/check_rust_python_sync.py` analyzes command/tool definitions and file parity.
- **Unit Testing**: Tests defined in `test_rust_python_sync.py` run checks in continuous integration.

### 8. Pixel Agents Dashboard (Visual Interface)
A gamified, real-time pixel-art dashboard showing active agent instances and status:
- **Draggable Agents**: CLI processes are rendered as active pixel-art characters in visual rooms (complete with desks, computers, bookshelves, and server racks).
- **Session Actions**: Terminate active agent sessions directly from the visual interface.
- **State Beacons**: Displays process statuses (thinking, executing, idle, closed) dynamically via color-coded status lights.

<img src="./visual_agents_webui.png" alt="Pixel Agents Visualizer" width="700" />

## Quick Start

### macOS Web UI app

To build an installable disk image on macOS, run `./scripts/package-macos-app.sh`.
It creates `Clawie-<version>.dmg` in Documents. Open the disk image and drag
Clawie into Applications, then launch it like any other app. The app bundles
the local backend and opens the Web UI in its own window; it does not need an
open terminal. The build requires Rust, the Apple command-line tools, and macOS.
Pass an output path to the script to choose a different location.

The local build is ad-hoc signed, not notarized by Apple. macOS may require
opening it through Finder's Open action or approving it in Privacy & Security.

1. Set up the workspace:
```bash
./clawie setup
```

2. Launch the Clawie agent REPL:
```bash
./clawie
```

By default, the launcher starts Clawie in your macOS home folder so the coding
agent can work across your Mac instead of being confined to the Clawie source
repository. Set `CLAWIE_WORKSPACE=/path/to/project` to start in a narrower
folder. Clawie shows the exact starting folder and asks for Mac-wide access
before the interactive session starts. Only `y` or `yes` continues; declining,
pressing Enter, or closing the prompt exits without starting the coding runtime.
macOS privacy protections still apply.

In an interactive terminal, Clawie opens a full-screen session with a right-hand
panel for the workspace, MCP servers, session time, token use, and estimated
cost at the current model's rates. Click **Open commands** to browse commands,
use the mouse wheel to scroll the conversation, click within a single-line
prompt to move the cursor, and click **Theme** or the model to change them.
Use **+** or Alt+N to open another tab;
each tab runs an independent session. Once you approve a folder, new tabs for
that same folder reuse the approval while Clawie stays open. A tab is
named from its first message; empty tabs are named Clawie 1, Clawie 2, and so on.
Click × to close an idle tab; clear any draft first. While a task is running,
click **+ New task** or press Alt+T to enter another prompt. Choose to queue it
in the same session or start a separate session in an isolated Git worktree.
The worktree starts from committed `HEAD`; uncommitted changes are not copied,
and its branch is not merged automatically. A different worktree requires its
own folder approval. Queued prompts remain in memory while Clawie is open.

The panel hides when the terminal is narrower than 84 columns; compact toolbar
buttons remain available when space permits. Set `CLAWIE_NO_TUI=1` to use the
original scrolling interface.

When launched from an interactive terminal, `./clawie` also checks its configured
GitHub remote for newer commits. If an update is available, Clawie shows a short
commit summary and asks before applying it. If accepted, Clawie builds the new
version in a temporary checkout before installing it. Declining or a failed
build starts the existing executable. Updates require a clean checkout and a
fast-forwardable branch, preserving local changes. If there is no existing
executable, the launcher builds the current checkout first.
Set `CLAWIE_SKIP_UPDATE_CHECK=1` to start without checking, or
`CLAWIE_UPDATE_REMOTE=name` to check a remote other than `origin`.

3. Work in these folders depending on focus:

- `rust-clawie` for CLI/runtime behavior
- `python-clawie` for Python-side mirrored modules and tooling

## Repository Layout

```text
Clawie/
├── README.md
├── clawie
├── rust-clawie/
└── python-clawie/
```

## Long Coding Sessions (Improved)

The runtime defaults were increased to better support longer sessions:

- `max_turns`: `64` (was lower)
- `max_budget_tokens`: `12000` (was lower)
- `compact_after_turns`: `48`
- `turn-loop --max-turns`: default `12`

You can tune these at runtime with environment variables:

```bash
export CLAWIE_MAX_TURNS=120
export CLAWIE_MAX_BUDGET_TOKENS=30000
export CLAWIE_COMPACT_AFTER_TURNS=80
export CLAWIE_STRUCTURED_OUTPUT=false
export CLAWIE_STRUCTURED_RETRY_LIMIT=2
./clawie
```

Notes:

- Invalid values fall back to defaults.
- Numeric values are clamped to at least `1`.

## Useful Commands

Run from repository root.

```bash
# Python-side summary
python3 -m python-clawie.src.main summary

# Run a stateful loop with explicit turn count
python3 -m python-clawie.src.main turn-loop "audit this module" --max-turns 30

# Resume an existing session
python3 -m python-clawie.src.main resume-session <session_id> "continue"

# Validate a CLI transport to infrastructure, e.g. a Codex-style local CLI
python3 -m python-clawie.src.main cli-bridge-mode codex --command "codex exec"

# Execute the CLI transport with a prompt appended as the final argument
python3 -m python-clawie.src.main cli-bridge-mode codex --command "codex exec" --prompt "inspect this workspace" --execute
```

## Use Cases & Workflows

### 1. Live Background Agent Monitoring (WebSocket Logs)
When running complex agent tasks (e.g. running a multi-turn audit session with `/lean-audit`), developers can launch the Web UI alongside their terminal and watch the agent's actions live.
*   **Workflow**:
    1. Start a CLI session: `./clawie`
    2. Open the Web UI by running `/webui` in the CLI REPL or by running `./clawie --webui`
    3. Click on the active room's terminal monitor inside the Web UI dashboard to open the Log Console.
    4. The console connects via WebSocket to `/ws-log?pid=<PID>` and streams process lifecycle updates, command elapsed times, and execution details in real time as the agent runs.

### 2. Code Improvement Review (Side-by-Side Diff)
When Clawie suggests changes to code files, you can review, edit, and apply them using the side-by-side split screen.
*   **Workflow**:
    1. Ask Clawie to improve a file: `"Optimize main.py"` (which generates a `.improvements.md` file).
    2. Open the Web UI and select the file from the workspace explorer sidebar.
    3. Click the **"Show Diff"** button at the top right of the editor.
    4. Compare the **Original File** (left pane, red deletions) and the **Improvements / Edited** (right pane, green additions).
    5. Switch back to the editor with **"Show Editor"** to make manual refinements, then click **"Save"**.

### 3. Continuous Parity Checking (Automated Pipelines)
To ensure that CLI runtime command/tool updates inside `rust-clawie` are mirrored properly inside `python-clawie` without creating feature drift:
*   **Workflow**:
    1. Run the sync check CLI tool: `./scripts/check_rust_python_sync.py`
    2. The tool outputs a detailed parity report comparing commands in Rust `commands.json` vs Python's snapshot, and tool specifications in Rust `tools/src/lib.rs` vs Python's snapshot.
    3. If there are missing files or content drifts, the script exits with code `1`, serving as a validator in Git hooks or CI pipelines.
    4. Run `python3 -m unittest python-clawie/tests/test_rust_python_sync.py` to assert package structure sync.

## Product Naming

- `Clawie`: product name
- `Jame`: parent brand
- `Jameclaw`: legacy/origin naming context

## Why This Package Exists

Earlier working copies were split across multiple local folders. This package keeps everything in one Git-ready structure so onboarding, development, and sharing are simpler.

<img src="./ShrimpAIR.png" alt="Jame mascot" width="260" />
