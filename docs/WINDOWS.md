# Windows

Claude Memory Manager builds, installs and runs on Windows 10/11 x64. This page
describes how the installed app behaves on Windows and where it differs from
macOS. Building and releasing, for both platforms, is in
[BUILDING.md](BUILDING.md). No Windows release has been published yet.

## What the installed app does

- **Installing.** `Claude Memory Manager_<version>_x64-setup.exe` installs for
  the current user without admin rights. It adds a Start menu shortcut and an
  entry in Settings → Apps → Installed apps (publisher "Byron Fichardt").
- **Starting it** opens the dashboard window with its taskbar button. Closing
  the window keeps the app running in the notification area (it may sit behind
  the `^` arrow); left click the icon to open the dashboard, right click for
  the menu, Quit is in the menu.
- **One copy.** Starting it again brings the window of the running copy
  forward. The two headless modes are not affected: Claude Code runs
  `--hook` and `--mcp-server` as often and as many at a time as it likes.
- **Start when I sign in** (Settings → General) is on after a fresh install.
  A start at sign-in stays in the notification area without opening the
  window. The switch writes the app's entry under the current user's `Run`
  registry key; switching the entry off in Windows Settings → Apps → Startup or
  in Task Manager is respected and shows as off in the app.
- **Claude Code.** On first start the app connects itself to the default
  Claude profile (`%USERPROFILE%\.claude`): the memory hook and permission in
  `settings.json`, the MCP server in `%USERPROFILE%\.claude.json`, the managed
  section in `CLAUDE.md`. It also imports that profile's memory files. Recall
  does not need the tray app to be running.
- **Removing it** from Settings → Apps takes the app out of Claude Code and
  removes the sign-in entry, and keeps the memories. To delete the memories as
  well, click Settings → Danger zone → **Uninstall cleanly** in the app first,
  then remove it from Settings → Apps. See [Uninstalling](#uninstalling).

## Building

See [BUILDING.md](BUILDING.md) for prerequisites and commands. Windows
specifics:

- The default build needs the Visual Studio **2022** C++ build tools: the
  embedding library links a prebuilt ONNX Runtime compiled against the 2022
  standard library, and with the 2019 tools the link fails with unresolved
  `__std_find_trivial_*` symbols. With only the 2019 tools, build with
  `npm run tauri:build:unsigned -- -- --no-default-features`, which leaves out
  the opt-in semantic index and nothing else.
- Windows-only build settings are in `src-tauri	auri.windows.conf.json`, which
  Tauri merges over `tauri.conf.json` on Windows only: the installer kind, the
  publisher and copyright shown by Windows, and the installer hook
  (`src-tauriwindowsinstaller-hooks.nsh`).
- **Only the NSIS installer is built**
  (`src-tauri	argeteleaseundle
sisClaude Memory Manager_<version>_x64-setup.exe`,
  per-user, no admin rights). An MSI would install for all users under Program
  Files and need admin rights, and a computer that has both kinds installed
  ends up with two copies that update separately. The updater publishes one
  Windows installer, so there is one.

## Where things live

| What | Path |
|------|------|
| Installed executable | `%LOCALAPPDATA%\Claude Memory Manager\claude-memory-manager.exe` |
| Data directory | `%USERPROFILE%\.claude-memory-manager\` (`memories.db`, `active-project.json`, `encountered-repos.json`, `first-run.json`, `perf.log`, `models\`) |
| Data directory override | `CLAUDE_MEMORY_DB_DIR` environment variable |
| WebView cache | `%LOCALAPPDATA%\com.claude-memory-manager.app\` |
| Claude Code config | `%USERPROFILE%\.claude\` (`settings.json`, `CLAUDE.md`) and `%USERPROFILE%\.claude.json` |
| Start menu shortcut | `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Claude Memory Manager.lnk` |
| Apps list entry | `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Claude Memory Manager` |
| Sign-in entry | value `Claude Memory Manager` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`: `"<exe>" --autostart` |

The data directory is the same `~/.claude-memory-manager` as on macOS; `~` is
the user profile folder. The app takes the profile folder from `USERPROFILE`,
as Claude Code does, and asks Windows only when that is not set.

## How it differs from macOS

- **Window and tray.** macOS is a menu-bar app whose window stays closed until
  asked for. On Windows starting the app opens the window (see above).
- **Start at sign-in.** A switch in Settings on Windows. On macOS Settings
  still explains how to add a Login Item by hand.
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
- The first-run setup runs once (`first-run.json` in the data directory records
  it). It runs again when that record exists but no profile has any piece of
  the app left, which is the state after removing the app from the Apps list
  and installing it again.

## Uninstalling

Two things can be removed, separately:

| | Takes the app out of Claude Code | Removes the sign-in entry | Deletes the memories | Removes the program |
|---|---|---|---|---|
| Settings → Apps → Uninstall | yes | yes | no | yes |
| "Uninstall cleanly" in the app | yes | yes | yes | no |

- **From the Apps list.** Before deleting the program, the uninstaller runs it
  once as `claude-memory-manager.exe --disconnect`, which removes the hook, the
  permission, the MCP server and the CLAUDE.md section from every profile, so
  no Claude Code session is left calling a program that is gone. The memories
  stay in `%USERPROFILE%\.claude-memory-manager\`; installing the app again
  picks them up and reconnects by itself. The uninstaller closes every running
  copy, including the memory tools of open Claude Code sessions.
- **"Uninstall cleanly"** also deletes the data directory. Windows will not
  delete a file that is open, so the app first closes its own database
  connections and stops the memory tools of open Claude Code sessions (other
  running copies of the same executable). If something else still has a file
  open, the result names the files that are left and the folder to delete after
  quitting. Claude Code sessions that were open keep the hook they started
  with: their next prompt recreates an empty data directory, so close them
  before uninstalling, or delete the folder again afterwards.
- Installing a new version by hand and choosing "uninstall before installing"
  runs the same uninstaller, so the app is briefly out of Claude Code; it
  connects itself again and restores the sign-in entry the next time it starts.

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

## Trying a build without touching the real setup

A build under test must not reach the real store or the real Claude profile.

- **A throwaway home.** Start the app with `USERPROFILE` pointing at an empty
  folder that contains `.claude\projects\`. The app and the `claude` CLI it
  runs both treat that folder as home: the store is created in
  `<folder>\.claude-memory-manager\`, the profile is `<folder>\.claude\`, and
  MCP registration lands in `<folder>\.claude.json`. This is a first start on a
  clean machine, and it is how first-run setup, the profile switches and
  "Uninstall cleanly" were checked.
- **`CLAUDE_MEMORY_DB_DIR`** alone redirects only the store, not the Claude
  profile. Never point it at a folder without a `memories.db` while the real
  store exists: the app moves the real database into it.
- **A second copy.** The installed app owns the single-copy lock, so a test
  build started next to it only brings the installed app's window forward. Set
  `CLAUDE_MEMORY_ALLOW_SECOND_COPY=1` to let the test build start.
- **A test installer.** To install and uninstall without replacing the real
  app, build with an extra config that renames it, for example
  `--config test.json` containing
  `{"productName": "Claude Memory Manager Test", "mainBinaryName": "claude-memory-manager-test", "identifier": "com.claude-memory-manager.test"}`.
  It gets its own install folder, Apps entry, sign-in entry and single-copy
  lock, and the installer only closes processes with that name. Keep
  `claude-memory-manager` in the binary name: that is how the app recognises
  its own hook.
- The window can be driven over the WebView2 debugging port:
  `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9333`.

## Updates

Releasing is described in [BUILDING.md](BUILDING.md#releasing). On Windows an
update downloads the new installer and runs it without questions. The installer
closes every running copy first, so open Claude Code sessions lose their memory
tools until they reconnect (`/mcp`) or are restarted; the hook keeps working.
Settings, the sign-in entry and the Claude Code connection are kept, and the
app comes back the way it was started (in the tray if it was started at
sign-in).

## Not done

- **No Windows release has been published**, so Settings → Updates has no
  Windows build to offer yet.
- **Unsigned.** The executable and installer are not code-signed, so
  SmartScreen warns when the installer is run. That needs a code-signing
  certificate; it is separate from the updater signing key.
- **Semantic index needs the 2022 build tools** (see Building). The model
  download and indexing have not been exercised on Windows.
