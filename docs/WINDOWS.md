# Windows

Claude Memory Manager builds and runs on Windows 10/11 x64 from source. There is
no prebuilt Windows release yet, and the in-app updater has nothing to offer on
Windows until one is published (see [Not working yet](#not-working-yet)).

## Building

Prerequisites:

- Rust stable (1.89 or newer) with the `x86_64-pc-windows-msvc` toolchain
- Node.js 20+
- WebView2 runtime (preinstalled on Windows 11)
- Visual Studio Build Tools with the C++ workload. **2022 (v143) is needed for
  the default build**: the embedding library links a prebuilt ONNX Runtime that
  was compiled against the 2022 standard library, and with the 2019 tools the
  link fails with unresolved `__std_find_trivial_*` symbols.

```powershell
npm ci
```

```powershell
npm run tauri:build:unsigned
```

`tauri:build:unsigned` is `tauri build` without updater artifacts, so it works
without the release signing key (`TAURI_SIGNING_PRIVATE_KEY`). Plain
`npm run tauri:build` fails at the very end without that key.

With only the 2019 build tools, leave the embedding model out:

```powershell
npm run tauri:build:unsigned -- -- --no-default-features
```

That build has everything except the opt-in semantic index (turning it on in
Settings returns an error saying so). Recall is unaffected: the hook and the MCP
server search with FTS5 and never load the model.

Do not use a bare `cargo build --release` to produce the app: without the Tauri
CLI the window loads the dev server URL instead of the bundled frontend. It is
fine for `--hook` / `--mcp-server` work.

Output:

| What | Where |
|------|-------|
| Executable | `src-tauri\target\release\claude-memory-manager.exe` |
| Installer (NSIS, per-user, no admin) | `src-tauri\target\release\bundle\nsis\Claude Memory Manager_<version>_x64-setup.exe` |
| Installer (MSI) | `src-tauri\target\release\bundle\msi\Claude Memory Manager_<version>_x64_en-US.msi` |

## Where things live

| What | Path |
|------|------|
| Installed executable (NSIS) | `%LOCALAPPDATA%\Claude Memory Manager\claude-memory-manager.exe` |
| Data directory | `%USERPROFILE%\.claude-memory-manager\` (`memories.db`, `active-project.json`, `encountered-repos.json`, `first-run.json`, `perf.log`, `models\`) |
| Data directory override | `CLAUDE_MEMORY_DB_DIR` environment variable |
| WebView cache | `%LOCALAPPDATA%\com.claude-memory-manager.app\` |
| Claude Code config | `%USERPROFILE%\.claude\` (`settings.json`, `CLAUDE.md`) |

The data directory is the same `~/.claude-memory-manager` as on macOS; `~` is
the user profile folder.

## How it differs from macOS

- **Tray.** The app lives in the notification area (it may start in the
  overflow flyout behind the `^` arrow). Left click opens the dashboard, right
  click opens the menu. Closing the window hides it; Quit is in the menu.
- **Hook entry.** Claude Code runs a shell-form hook in Git Bash when it is
  installed and in PowerShell when it is not, and no one quoting of a path with
  spaces works in both. So on Windows the installer writes the exec form, which
  starts the program directly:

  ```json
  {
    "type": "command",
    "command": "C:\\Users\\<you>\\AppData\\Local\\Claude Memory Manager\\claude-memory-manager.exe",
    "args": ["--hook"],
    "timeout": 10
  }
  ```

- **Claude Code CLI.** Looked up at `%USERPROFILE%\.local\bin\claude.exe`
  (native installer), then on `PATH` as `claude.exe` or `claude.cmd` (npm).
- **Organizer and dreamer prompts** go to `claude -p` on stdin rather than as an
  argument, because Windows caps a command line at 32,767 characters.
- **Sign in** (Settings → Organizer account) opens a console window running
  `claude auth login`.
- **Project identity.** A project is keyed by its path as text. On Windows the
  key is always backslashes with an upper-case drive letter and no trailing
  separator (`D:\projects\personal\hearth`), whichever spelling Claude Code,
  Git or Git Bash handed over (`d:/…`, `/d/…`, `\\?\D:\…`). Project paths
  written into the store by hand should use that form. Unix-style paths from a
  store that came from another machine are left exactly as they are.

## Claude profiles (macOS and Windows)

A profile is one Claude Code config directory: the default `~/.claude`, or a
`~/.claude-*` directory used through `CLAUDE_CONFIG_DIR`. Settings → Claude Code
integration → **Claude profiles** lists every profile on the machine with a
switch.

- A fresh install is in use with the default profile only.
- Switching a profile on installs the hook, MCP server, permission and CLAUDE.md
  section there and imports its memory files. Switching it off removes them.
  The memory store is shared and is never touched by the switch.
- An existing install keeps every profile it was already installed in.
- At least one profile stays on; "Uninstall cleanly" removes the app from all.
- The default profile's MCP server is registered without `CLAUDE_CONFIG_DIR`,
  so it lands in `~/.claude.json`, which is what a plain `claude` session reads.
  A named profile is registered with `CLAUDE_CONFIG_DIR` pointing at it, which
  puts it in that directory's own `.claude.json`. If the default profile is also
  used through `CLAUDE_CONFIG_DIR=~/.claude` (there is a `~/.claude/.claude.json`),
  both files are kept in step.

## Trying the modes by hand

The release executable is a GUI program, so a console shows its output only
when it is piped:

```powershell
'{"prompt":"docker deploy","session_id":"x","cwd":"C:\\"}' | & "$env:LOCALAPPDATA\Claude Memory Manager\claude-memory-manager.exe" --hook | Out-String
```

```powershell
'{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | & "$env:LOCALAPPDATA\Claude Memory Manager\claude-memory-manager.exe" --mcp-server | Out-String
```

To check that a store copied from another machine opens here (row count, FTS5
search, sqlite-vec search), without writing to it:

```powershell
$env:CMM_VERIFY_DB = "D:\path\to\memories.db"; cargo test --manifest-path src-tauri\Cargo.toml --no-default-features --lib store::smoke_test::tests::existing_store -- --ignored --nocapture
```

## Not working yet

- **No Windows release, so no in-app update.** `latest.json` lists only
  `darwin-aarch64` and `scripts/generate-latest-json.sh` only knows the macOS
  bundle, so Settings → Updates has no Windows build to offer until a signed
  NSIS installer and a `windows-x86_64` entry are published.
- **"Uninstall cleanly" leaves the database files.** Windows will not delete
  open files, so the last step fails while the app (or any Claude Code session
  running the MCP server) has `memories.db` open. Everything else is removed;
  delete `%USERPROFILE%\.claude-memory-manager\` by hand after quitting both.
- **Unsigned.** The executable and installers are not code-signed, so
  SmartScreen warns on first run.
- **Semantic index needs the 2022 build tools** (see Building). The model
  download and indexing have not been exercised on Windows.
