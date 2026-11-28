# Building and releasing

How to build Claude Memory Manager from this repository on macOS and Windows,
and how to cut a release that the in-app updater can install.

Everything a build needs is in the repository, with one exception: the updater
signing key, which is secret and only needed for a release (see
[What is not in the repository](#what-is-not-in-the-repository)).

## Layout

| Path | What |
|------|------|
| `src/` | Vue 3 frontend (the dashboard window) |
| `src-tauri/src/` | Rust backend: the tray app, `--hook`, `--mcp-server` |
| `src-tauri/tauri.conf.json` | App and bundle settings for every platform |
| `src-tauri/tauri.windows.conf.json` | Windows-only settings, merged over the above on Windows only |
| `src-tauri/tauri.unsigned.conf.json` | Turns updater artifacts off, for builds without the signing key |
| `src-tauri/Info.plist` | macOS: no Dock icon (`LSUIElement`) |
| `src-tauri/windows/installer-hooks.nsh` | Windows: extra uninstaller step |
| `src-tauri/icons/` | App and tray icons for all platforms |
| `scripts/generate-latest-json.mjs` | Writes the updater manifest for a release |
| `latest.json` | The updater manifest of the last release (see [Releasing](#releasing)) |

Generated and never committed: `node_modules/`, `dist/`, `src-tauri/target/`,
`src-tauri/gen/`.

## Prerequisites

Both platforms:

- Rust stable, 1.89 or newer (`rustup`; `src-tauri/rust-toolchain.toml` selects stable)
- Node.js 20 or newer
- The Claude Code CLI is not needed to build. The app needs it at run time.

macOS:

- Xcode Command Line Tools (`xcode-select --install`)

Windows 10/11 x64:

- The `x86_64-pc-windows-msvc` Rust toolchain
- WebView2 runtime (preinstalled on Windows 11)
- Visual Studio Build Tools with the C++ workload, **2022 (v143) for a full
  build**. The embedding model's ONNX Runtime does not link with the 2019
  tools; see [Without the embedding model](#without-the-embedding-model).

## Build

```bash
npm ci
```

```bash
npm run tauri:build:unsigned
```

That type-checks and bundles the frontend, compiles the Rust side and packages
the app, without needing the signing key. A first build takes several minutes.

| Platform | Output under `src-tauri/target/release/` |
|----------|------------------------------------------|
| macOS | `bundle/macos/Claude Memory Manager.app`, `bundle/dmg/Claude Memory Manager_<version>_aarch64.dmg` |
| Windows | `claude-memory-manager.exe`, `bundle/nsis/Claude Memory Manager_<version>_x64-setup.exe` |

Plain `npm run tauri:build` also produces the signed updater artifacts and
fails at the very end without `TAURI_SIGNING_PRIVATE_KEY`.

Do not use a bare `cargo build --release` to produce the app: without the Tauri
CLI the window loads the dev server URL instead of the bundled frontend. It is
fine for `--hook` / `--mcp-server` work.

Development, with hot reload for the frontend:

```bash
npm run tauri:dev
```

### Without the embedding model

The opt-in semantic index uses a local embedding model, compiled in by the
default-on cargo feature `embeddings`. To build without it (for example on
Windows with only the 2019 build tools):

```bash
npm run tauri:build:unsigned -- -- --no-default-features
```

Everything else works; switching the semantic index on in Settings then says it
is not available. Recall never uses the model.

## Checks

```bash
cargo test --manifest-path src-tauri/Cargo.toml --lib
```

```bash
npx vue-tsc --noEmit
```

```bash
node --test scripts/generate-latest-json.test.mjs
```

Add `--no-default-features` to the cargo command when building without the
embedding model. The Rust tests use their own temporary store and, on Windows,
a scratch registry key; they do not touch `~/.claude-memory-manager` or
`~/.claude`.

## Platform notes

- **macOS** is a menu-bar app: no Dock icon, the window stays closed until
  "Open Dashboard". The build is not notarized, so a downloaded copy needs its
  quarantine flag removed (see the README).
- **Windows** behaves like an installed desktop app: see
  [WINDOWS.md](WINDOWS.md) for what the installer registers, how the app starts,
  how to uninstall it, and how to try a build without touching a real setup.
- Platform differences in the code are behind `cfg(windows)` /
  `cfg(target_os = "macos")` and collected in
  `src-tauri/src/services/platform.rs` and `autostart.rs`. Windows-only crates
  are under `[target.'cfg(windows)'.dependencies]` in `src-tauri/Cargo.toml`.
- `tauri-plugin-single-instance` is pinned to `~2.4`: 2.5 and later need Tauri
  2.12, and letting it float upgrades the whole Tauri stack for both platforms.

## What is not in the repository

- **The updater signing key.** Updates are verified against the public key in
  `tauri.conf.json` (`plugins.updater.pubkey`). The matching private key is kept
  outside the repository, by convention at `~/.tauri/claude-memory-manager.key`,
  and has no password. Every release for every platform must be signed with
  this same key: an app only accepts updates signed with the key it was built
  against. `*.key` and `.env*` are ignored by git; never commit it.
- **Code-signing certificates.** None are used. macOS builds are not notarized
  and Windows builds are not Authenticode-signed, so both operating systems
  warn about a downloaded copy.
- **Memory databases.** `*.db` files are ignored by git.

## Releasing

Releases are made by hand, from a `release/v<version>` branch. A release has
one `latest.json` that lists every platform, and the macOS and Windows builds
are made on different computers, so the manifest is built up in two steps.

### 1. Version

Set the new version in three files, then refresh the lock file:

- `package.json`
- `src-tauri/Cargo.toml`
- `src-tauri/tauri.conf.json`

```bash
cargo check --manifest-path src-tauri/Cargo.toml
```

Commit and push, so both computers build the same commit.

### 2. Build with the signing key

The variable holds the key's contents, not its path.

macOS:

```bash
TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/claude-memory-manager.key)" TAURI_SIGNING_PRIVATE_KEY_PASSWORD="" npm run tauri:build -- --bundles app
```

This leaves `Claude Memory Manager.app`, `Claude Memory Manager.app.tar.gz` and
`Claude Memory Manager.app.tar.gz.sig` in
`src-tauri/target/release/bundle/macos/`. The `.tar.gz` is what the updater
downloads. For people downloading by hand, package the `.app` yourself (Tauri's
own DMG step has failed here before and takes the updater archive down with it):

```bash
mkdir -p stage && cp -R "src-tauri/target/release/bundle/macos/Claude Memory Manager.app" stage/ && ln -s /Applications stage/Applications
```

```bash
hdiutil create -volname "Claude Memory Manager" -srcfolder stage -format UDZO "Claude-Memory-Manager_<version>_aarch64.dmg"
```

```bash
ditto -c -k --keepParent "src-tauri/target/release/bundle/macos/Claude Memory Manager.app" "Claude-Memory-Manager_<version>_aarch64.zip"
```

```bash
shasum -a 256 Claude-Memory-Manager_<version>_aarch64.dmg Claude-Memory-Manager_<version>_aarch64.zip > checksums.sha256
```

Windows (PowerShell):

```powershell
$env:TAURI_SIGNING_PRIVATE_KEY = Get-Content -Raw "$HOME\.tauri\claude-memory-manager.key"; $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ""; npm run tauri:build
```

This leaves `Claude Memory Manager_<version>_x64-setup.exe` and its `.sig` in
`src-tauri\target\release\bundle\nsis\`. The installer is what a person
downloads and also what the updater downloads.

### 3. The updater manifest

On each computer, after its build:

```bash
node scripts/generate-latest-json.mjs <version> "Release notes."
```

The script writes `latest.json` in the repository root. It adds the build it
finds on this computer (`darwin-aarch64`, `darwin-x86_64` or `windows-x86_64`)
and keeps the platforms already listed for the same version; entries from an
older version are dropped. So: run it on the first computer, bring `latest.json`
to the second (commit and pull it, or copy it), and run it again there.

A platform that is missing from `latest.json` gets an error when that app
checks for updates, so a release normally carries both. `scripts/generate-latest-json.sh`
is the same script under its old name.

### 4. Publish

Create the GitHub release `v<version>` and upload:

| Asset | From |
|-------|------|
| `Claude Memory Manager.app.tar.gz` and `.sig` | macOS build (do not rename: `latest.json` points at this name) |
| `Claude-Memory-Manager_<version>_aarch64.dmg` and `.zip` | packaged in step 2 |
| `checksums.sha256` | step 2 |
| `Claude Memory Manager_<version>_x64-setup.exe` and `.sig` | Windows build (do not rename) |
| `latest.json` | step 3, after both computers have added their build |

GitHub serves an asset under its file name with spaces turned into dots
(`Claude.Memory.Manager.app.tar.gz`, `Claude.Memory.Manager_<version>_x64-setup.exe`),
which is what `latest.json` points at. `latest.json` has to be a release asset:
the app reads
`https://github.com/byronfichardt/claude-memory-manager/releases/latest/download/latest.json`,
not the copy in the repository.

Then commit the updated `latest.json` and `checksums.sha256` and merge the
release branch into `main` with a merge commit.

### 5. Check

```bash
curl -sL https://github.com/byronfichardt/claude-memory-manager/releases/latest/download/latest.json
```

It should show the new version and both platforms. Then, from an installed copy
of the previous version on each platform: Settings → Updates → Check for
updates → Install.

What an update does to a running app:

- **macOS**: replaces the app bundle and relaunches.
- **Windows**: runs the new installer without questions. The installer closes
  every running copy first, so open Claude Code sessions lose their memory
  tools until they reconnect (`/mcp`) or are restarted; the hook keeps working.
  Settings, the sign-in entry and the Claude Code connection are kept.
