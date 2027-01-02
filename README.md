<div align="center">

<img src="native/packaging/icons/icon.png" alt="Mergeon Logo" width="112" height="112" />

# Mergeon

**A fast, GPU-accelerated desktop Git client written in Rust with [GPUI](https://www.gpui.rs/).**

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![CI](https://github.com/Spilveru/mergeon/actions/workflows/ci.yml/badge.svg)](https://github.com/Spilveru/mergeon/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/Spilveru/mergeon?display_name=tag)](https://github.com/Spilveru/mergeon/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-Edition%202024-orange.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Linux%20%7C%20Windows*%20%7C%20macOS*-lightgrey.svg)](#installation)

*Fast, native, keyboard-friendly Git workflows inspired by Fork — built for Linux, Windows, and macOS.*

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/commits-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/commits-light.png" />
  <img src="docs/screenshots/commits-dark.png" alt="Mergeon commit graph and history view" width="100%" />
</picture>

</div>

---

## Screenshots

<table>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/changes-dark.png" alt="Mergeon Local Changes and syntax-highlighted diff" />
      <br /><sub><b>Local Changes & Diff</b> — Stage/unstage by file, hunk, or line with syntax-highlighted diffs</sub>
    </td>
    <td width="50%">
      <img src="docs/screenshots/palette-dark.png" alt="Mergeon Command Palette" />
      <br /><sub><b>Command Palette (<code>Ctrl+Shift+P</code>)</b> — Jump to commands, <code>@branches</code>, <code>#repos</code>, and <code>/files</code></sub>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="docs/screenshots/canvas-light.png" alt="Mergeon Live Canvas with Working Changes, Changed Files, and linked worktrees" />
      <br /><sub><b>Live Canvas</b> — Interactive read-only branch canvas with corridor-routed curves, live <code>Working Changes</code>, scrollable <code>Changed Files</code>, and linked worktrees</sub>
    </td>
    <td width="50%">
      <img src="docs/screenshots/commits-light.png" alt="Mergeon Light Theme" />
      <br /><sub><b>Light & Dark Themes</b> — Crisp native GPU-rendered UI with visual branch graph</sub>
    </td>
  </tr>
</table>

## Features

| Area | Highlights |
| --- | --- |
| **Commit History & Graph** | Visual commit graph, multi-commit selection, batch cherry-pick/revert, ref badges, search by message, author (`author:`), path (`path:`), branch (`branch:`), date (`after:`/`before:`), or code (`code:`/`regex:`) |
| **Local Changes & Diff** | Unified & split diffs with tree-sitter syntax highlighting, stage/unstage/discard by file, hunk, or individual lines, whole-file toggle, image diffs, in-diff search (`Ctrl+F` / `F7`) |
| **3-Way Conflict Resolver** | Built-in conflict resolution for text, binary, rename, and add/delete conflicts with ours/theirs/base panels and continue/abort/skip controls |
| **Branches, Worktrees & Stashes** | Interactive rebase, fixups & autosquash, branch comparison (`A...B` and direct), merged branch cleanup, selective stashes, Git worktrees, tags, remotes, and submodules |
| **Undo / Redo** | Per-repository undo/redo stack (`Ctrl+Z` / `Ctrl+Y`) covering commits, amends, merges, rebases, resets, branch/tag/stash ops, and file discards |
| **GitHub Integration** | OAuth device flow sign-in, repository browser & cloning, Pull Requests & CI check status right in the sidebar and status bar |
| **Live Canvas** | Read-only pan/zoom visual canvas (`H` Horizontal/Vertical, `Z` Zen Mode, `F` Scope & Depth filter) with corridor-routed branch curves, compact cards by default (optional commit details), draggable cards with elastic wires (`R` Tidy), live `Working Changes` hub (1–5 file satellites or automatic scrollable `Changed Files` card for 6+ files), linked worktree mini-hubs, and Diff Spotlight / floating Dock |
| **Remote Watch (Tailscale)** | Pair Mergeon Desktop with a headless, strictly read-only `mergeon-watch` daemon on a remote Linux server/VPS over Tailscale — browse remote repos in the Home sidebar and monitor live commits, worktrees, and working changes over SSE |
| **Workspace & Productivity** | Multi-repo tabs with named workspaces (repo groups), customizable keyboard shortcuts (`Ctrl+/`) with direct Fetch/Pull/Push and remembered dialog options, preview/pinned file tabs, file history (`--follow`) & navigable blame, command palette (`Ctrl+Shift+P`), light & dark themes, per-repo serialized Git mutation queue |

## Installation

Download prebuilt packages from [GitHub Releases](https://github.com/Spilveru/mergeon/releases/latest):

- **Linux (x86_64):** `.AppImage` (supports signed auto-updates) and `.deb` (Debian/Ubuntu, glibc ≥ 2.35)
- **Windows (x86_64) *(Beta)*:** `Mergeon-Setup-<version>.exe` (per-user NSIS installer)
- **macOS (Apple Silicon) *(Beta)*:** `Mergeon-<version>-arm64-mac.zip` (from the release after 0.22.2) — see [first launch on macOS](#first-launch-on-macos)
- **Remote Watch Daemon (Linux x86_64):** `mergeon-watch-<version>-linux-x86_64.tar.gz` — standalone read-only headless daemon for watching repositories on a VPS over Tailscale (glibc ≥ 2.35)

> **Note:** Linux packages are built and verified end-to-end on real targets. Windows and macOS builds are compiled in CI and currently considered **beta** until broader real-hardware testing is complete — bug reports are very welcome!

### First launch on macOS

The app is not notarized by Apple, so macOS blocks it the first time:

1. Unzip the file and move `Mergeon.app` to *Applications*.
2. Open it and close the warning.
3. Go to *System Settings → Privacy & Security*, scroll to *Security* and click *Open Anyway*.

macOS builds tell you when there is a new version, but you install it by hand.

## Live Canvas & Remote Watch

### Local Live Canvas
Open any repository and switch to **Live Canvas** from the sidebar (or Command Palette `Ctrl+Shift+P` → *Open Live Canvas*) for a calm, read-only visual map of branches, merges, linked worktrees, and live uncommitted edits:

- **Navigation & Layout:** Drag background to pan, scroll to zoom (`35%–200%`), `0` to recenter on `HEAD`, `H` to toggle Vertical/Horizontal, `Z` for Zen Mode, and `F` to filter branch scope, commit depth, worktrees, or toggle commit details.
- **Draggable & Elastic:** Drag any commit card, `Working Changes` hub, file satellite, `Changed Files` header, or linked worktree card to rearrange your view, then press `R` (**Tidy**) to snap back to the clean corridor-routed layout.
- **Diff Spotlight:** Click any changed file or commit to inspect syntax-highlighted unified/split diffs without leaving the canvas.

### Remote Watch over Tailscale (`mergeon-watch`)
Watch repositories hosted on a remote Linux machine or VPS directly from Mergeon Desktop (100% read-only; `mergeon-remote-host` and `mergeon-observe` have zero write-operation dependencies):

```bash
# 1. Install the prebuilt Linux x86_64 daemon (from GitHub Releases)
VERSION=0.24.1
BASE=https://github.com/Spilveru/mergeon/releases/download/v$VERSION
curl -LO "$BASE/mergeon-watch-$VERSION-linux-x86_64.tar.gz"
curl -LO "$BASE/mergeon-watch-$VERSION-linux-x86_64.tar.gz.sha256"
sha256sum -c "mergeon-watch-$VERSION-linux-x86_64.tar.gz.sha256"
mkdir -p ~/.local/bin
tar -xzf "mergeon-watch-$VERSION-linux-x86_64.tar.gz" -C ~/.local/bin
# Or build from source:
# cd native && cargo build --release -p mergeon-remote-host --bin mergeon-watch

# 2. Install & start a systemd --user service that watches every git repo under ~/projects
#    (binds to the machine's Tailscale IP, port 7420 by default)
~/.local/bin/mergeon-watch service install --mode roots --root ~/projects

# 3. Print a one-time pairing link (mergeon://pair?host=…, valid for 10 minutes)
~/.local/bin/mergeon-watch pair
```

Then, in Mergeon Desktop, open **Home → Pair machine…** and paste the link; the server's repositories appear under **Remote** in the Home sidebar.

- **Exposure modes (`--mode`):** `mergeon` (default — repositories registered in Mergeon on that machine), `roots` (git repos discovered under one or more `--root <dir>`, up to `--max-depth`, default 3), or `all` (browse the host filesystem).
- **Protocol version:** linked worktree inspection and live net branch diff require `mergeon-watch` v0.18+ (protocol v2); older daemons continue working for main-checkout observation until upgraded.
- **Desktop as host:** another Mergeon Desktop can share its repositories without the daemon via **Settings → Remote Watch → Enable local read-only watch host**.
- **Agent status:** run `mergeon-watch hooks install` on the host (it backs up `~/.claude/settings.json` first; `hooks uninstall` removes them) and the remote tab and Live Canvas show what each Claude Code session in an exposed repository is doing (working, needs your input, finished), with a desktop notification when one needs you. Requires a `mergeon-watch` newer than v0.20.1 (protocol v3); `serve --no-agent-status` turns it off.
- **Manage the daemon:** `mergeon-watch service status`, `mergeon-watch sessions`, `mergeon-watch revoke <session-id>`, `mergeon-watch service uninstall`, and `mergeon-watch --help`.
- **Security:** the desktop only connects to Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`, `*.ts.net`) or loopback hosts; pairing links are single-use and short-lived, the host stores only hashes of codes and tokens, and desktop credentials are kept encrypted via the OS keyring.

## Building from Source

All source code lives in [`native/`](native/). Mergeon requires **Rust stable** (Edition 2024, see [`native/rust-toolchain.toml`](native/rust-toolchain.toml)) and **Git**.

### 1. Install System Dependencies

<details>
<summary><b>Linux (Debian / Ubuntu)</b></summary>

```bash
sudo apt-get update && sudo apt-get install -y \
  build-essential clang cmake pkg-config git python3 \
  libasound2-dev libfontconfig-dev libfreetype-dev libssl-dev \
  libvulkan-dev libwayland-dev libx11-xcb-dev libxcb1-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libzstd-dev
```

For running GUI tests on a headless machine, also install `xvfb openbox mesa-vulkan-drivers`.
</details>

<details>
<summary><b>Windows</b></summary>

- Install [Rustup](https://rustup.rs/) with the MSVC toolchain (`x86_64-pc-windows-msvc`) and Visual Studio C++ Build Tools.
- Optional: install LLVM (`lld-link`) for faster test linking, and NSIS 3.x to build installers.
</details>

<details>
<summary><b>macOS</b></summary>

- Install Xcode Command Line Tools (including the Metal Toolchain for GPUI shaders) and [Rustup](https://rustup.rs/).
</details>

### 2. Run & Test

```bash
git clone https://github.com/Spilveru/mergeon.git
cd mergeon/native

# Launch Mergeon
cargo run -p mergeon

# Run the full test suite (use tools/in-x.sh on headless Linux)
cargo test --workspace --locked

# Lint & formatting checks
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
```

## Architecture

Mergeon is structured as a layered Cargo workspace inside [`native/crates/`](native/crates/):

```text
mergeon (desktop binary, window shell, command palette, global shortcuts)
   └─ mergeon-view-{home, sidebar, toolbar, commits, changes, diff, canvas} + mergeon-ui
         └─ mergeon-app (AppModel GPUI entity, async flows, undo stack)
               └─ mergeon-backend (synchronous facade, OS keyring AES-256-GCM cipher, shell)
                     └─ mergeon-git-ops · mergeon-git-query · mergeon-runtime
                        mergeon-observe · mergeon-remote-{protocol, host, client}
                        mergeon-gitcmd · mergeon-model · mergeon-store
                        mergeon-github · mergeon-updater
```

Additional technical documentation lives in [`native/docs/`](native/docs/) (`app-layer.md`, `app-api.md`, `ui-components.md`, `packaging.md`).

### Vendored GPUI (`native/vendor/gpui-pre`)

Mergeon currently vendors a snapshot of `gpui-pre 0.3.7` (Zed's GPUI, Apache-2.0) with 4 small UI fixes documented in [`native/vendor/gpui-pre/MERGEON.md`](native/vendor/gpui-pre/MERGEON.md). Those patches remain licensed under **Apache-2.0** for upstream compatibility.

## Configuration & Releases

- **GitHub OAuth:** Uses GitHub's public OAuth Device Flow (no client secret). Override with `MERGEON_GITHUB_CLIENT_ID` if building a fork with your own OAuth/GitHub App (see [`.env.example`](.env.example)).
- **Signed Auto-Updates:** Releases built by [`.github/workflows/release.yml`](.github/workflows/release.yml) generate `latest*.yml` manifests signed with **Ed25519** (`latest*.yml.sig`) via `mergeon-manifest-check` (`MERGEON_UPDATE_SIGNING_KEY` secret + `MERGEON_UPDATE_PUBLIC_KEY` variable). Packaged builds enforce HTTPS and verify both the Ed25519 manifest signature and the installer SHA-512 checksum.

## Security

Please report security issues privately using [GitHub Security Advisories](https://github.com/Spilveru/mergeon/security/advisories/new). See [`SECURITY.md`](SECURITY.md) for details.

## Privacy

Mergeon has no telemetry, analytics or Mergeon account. See [`PRIVACY.md`](PRIVACY.md) for what it stores on your computer and which services it connects to.

## Contributing

Contributions, bug reports, and ideas are welcome! Please read [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) before opening a pull request.

## License

Mergeon is licensed under the **GNU General Public License v3.0 or later** ([`LICENSE`](LICENSE)).
Third-party licenses and attributions are listed in [`native/THIRD-PARTY-NOTICES.md`](native/THIRD-PARTY-NOTICES.md).
