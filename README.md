<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/zerocast-wordmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/zerocast-wordmark-light.svg">
    <img alt="ZeroCast" src="assets/zerocast-wordmark-dark.svg" width="320">
  </picture>
</p>

<p align="center">
  <strong>English</strong> | <a href="README.vi.md">Tiếng Việt</a>
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Platform: Windows 10/11 x64" src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4.svg">
  <img alt="Rust 1.95+" src="https://img.shields.io/badge/rust-1.95%2B-orange.svg">
  <a href="https://github.com/kidrainzboy/ZeroCast/releases/latest"><img alt="Latest Release: v0.6.2" src="https://img.shields.io/badge/release-v0.6.2-10B981.svg"></a>
</p>

**ZeroCast** is an ultra-low-latency Windows LAN Remote Desktop, standalone **OBS Studio** Source plugin (`zerocast-obs.dll`), and BLAKE3 delta folder sync suite — written **100% in Rust** (`x86_64-pc-windows-msvc`), with **zero FFmpeg, zero WebView2, and zero JavaScript**.

Modern desktop UI built with `shadcn-egui` featuring **Dark / Light / System** themes and instant **English / Vietnamese** language switching inside the app.

---

## Key Features

- **GPU Zero-Copy Video Pipeline (Windows 10/11)**:
  - **Server**: `IDXGIOutputDuplication` → `ID3D11VideoProcessor` (BGRA → NV12) → `IMFDXGIDeviceManager` → **Media Foundation HW MFT** (H.264 / HEVC).
  - **Client**: Hardware NV12 decoding → HLSL BT.709 shader directly onto a **Direct D3D11 Flip-Model SwapChain** (`ALLOW_TEARING` + `SetMaximumFrameLatency(1)`), with zero GPU → CPU readback.
  - Automatic recovery from `DXGI_ERROR_ACCESS_LOST`, resolution changes, fullscreen game transitions, and LAN/Wi-Fi drops (**Auto-Reconnect**).
- **1-Encode-to-N-Subscribers**:
  - The server encodes each monitor **once** and fans out the bitstream concurrently to multiple clients and OBS Studio instances.
- **Audio & 3D-Game-Ready Input**:
  - System audio via **WASAPI Loopback → Opus (48 kHz stereo, 10 ms frames)**.
  - Relative mouse (`WM_INPUT` Raw Input), absolute mouse with multi-monitor normalized-to-virtual-desktop mapping, scancode keyboard (`SendInput`), and two-way clipboard sync.
- **Standalone OBS Studio Plugin (`zerocast-obs.dll`)**:
  - Supports OBS Studio 30+/31+ 64-bit (`ZeroCast Screen`), pulling video and audio directly over LAN without launching the ZeroCast Client app.
  - Optional **Zero-Copy GPU Shared Texture** (`gs_texture_open_shared`) on matching GPU adapters, with automatic fallback to NV12 staging across different adapters.
- **Independent File Transfer & Multi-Device Folder Sync (BLAKE3 Delta + Dynamic QoS)**:
  - Runs standalone in **Files & Sync** without enabling screen sharing; automatically restores on launch and stays running in the system tray.
  - Supports multiple **Folder IDs** and simultaneous connections to multiple target hosts (per-peer baselines).
  - Multi-file drag-and-drop into the ZeroCast window or onto the remote desktop session — including **remote drop-to-folder** targeting active File Explorer tabs or the Desktop — plus a live-configurable receive directory on the server.
  - Continuous folder sync (`Two-Way`, `Send-Only`, `Receive-Only`) with `.zerocastignore` support, safe `.sync-conflict-*` conflict copies, and **Dynamic QoS Yield** that throttles transfers during 60–144 Hz streams.
- **Windows Session-0 Service + Session-1 Agent & Autostart**:
  - Run `zerocast-daemon` in user mode, install it as a **Windows Service** to control the lock screen and UAC prompts, or enable **Task Scheduler** logon autostart (with optional elevation).
- **End-to-End Security**:
  - Automatic LAN discovery via mDNS-SD (`_zerocast._udp.local.`), **QUIC TLS 1.3** handshake + **Ed25519 TOFU** certificate pinning (`known_servers.json`).
  - Mutual TLS 1.3 channel-bound **Argon2id + HMAC-SHA256** PSK authentication with **two separate passwords** for Screen Sharing (`Control` / `ObsViewOnly`) and File Sync (`FileSync`), supporting live IPC updates and strict per-role isolation.
  - **DPAPI-encrypted** secret storage with restricted NTFS ACLs and secret redaction in logs.
  - UDP media transport encrypted with **ChaCha20-Poly1305 AEAD** (derived from TLS 1.3 `export_keying_material`) + optional **XOR FEC** for Wi-Fi packet loss resilience.

---

## Workspace Architecture

| Crate | Responsibility |
| :--- | :--- |
| `zerocast-protocol` | Wire protocol (`postcard`), UDP AEAD headers, XOR FEC, Argon2id/HMAC PSK auth, Named Pipe IPC |
| `zerocast-net` | mDNS-SD discovery (`_zerocast._udp.local.`), QUIC TLS 1.3 + TOFU, DPAPI secret store, raw UDP AEAD, `BandwidthGovernor` (QoS) |
| `zerocast-media` | DXGI Desktop Duplication, D3D11 BGRA↔NV12, Shared GPU Texture, MF HW MFT enc/dec, WASAPI + Opus, 1→N fan-out |
| `zerocast-input` | `WM_INPUT` Raw Input capture, `SendInput` scancode/mouse injection, multi-monitor mapping, clipboard sync |
| `zerocast-sync` | Resumable file transfer & folder sync (`notify` + `rusqlite` + BLAKE3 delta + `.zerocastignore`) |
| `zerocast-daemon` | Background daemon (QUIC/UDP server, fan-out, sync engine, drop-target resolver, Named Pipe IPC, Windows Service Session-0 + Session-1 worker) |
| `zerocast-app` | Desktop GUI `zerocast.exe` (`winit` + Direct D3D11 SwapChain + `shadcn-egui` EN/VI + System Tray + Task Scheduler autostart) |
| `zerocast-obs` | OBS Studio 64-bit C-ABI `cdylib` plugin (`zerocast_obs.dll`) |

---

## Installation (Windows 10/11 64-bit)

### Option 1: Pre-built Installer or Portable ZIP
Download the latest release (`v0.6.2`) from [GitHub Releases](https://github.com/kidrainzboy/ZeroCast/releases/latest):
- **Installer**: `ZeroCast-Setup-0.6.2-x64.exe` (creates shortcuts, optionally installs `zerocast-obs.dll`, adds Windows Firewall rules, and registers optional logon autostart).
- **Portable**: extract `ZeroCast-0.6.2-win64-portable.zip` and run `zerocast.exe`.

### Option 2: Build from Source
Requirements: **Rust 1.95+ (`x86_64-pc-windows-msvc`)**, Windows 10/11 SDK, and (optional, for `.exe` packaging) **Inno Setup 6**.

```powershell
# Run workspace tests
cargo test --workspace

# Build release binaries for the app, daemon, and OBS plugin
cargo build --release -p zerocast-app -p zerocast-daemon -p zerocast-obs

# Or build both the Portable ZIP and Windows Installer into dist/
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
```

---

## Quick Start

### 1. Start the Server (Host Mode)
- **Via GUI**: Open `zerocast.exe` → **Screen Sharing (Server)** → set your **Screen Sharing Password** (default `zerocast`, applied live for Remote Desktop & OBS) and **Receive Folder** → click **Start Sharing**.
- **Via CLI**:
  ```powershell
  # Separate Screen Sharing and File Sync passwords (if --sync-password is omitted, --password is used for both)
  zerocast-daemon.exe server --password "screen-password" --sync-password "sync-password"
  ```
- **Run as a Windows Service (lock screen & UAC support)** — open PowerShell as **Administrator**:
  ```powershell
  zerocast-daemon.exe install-service --password "screen-password" --sync-password "sync-password"
  sc.exe start ZeroCastService
  ```

### 2. Folder Sync & Quick File Transfer (No Screen Sharing Required)
- Open `zerocast.exe` → **Files & Sync** → set **File Sync Password (this device)** (completely separate from the screen sharing password, applied live on blur) → click **Enable Sync** (you can leave **Screen Sharing** off).
- Under **Folder Sync**, register one or more Folder IDs and pair them with target servers using each peer's File Sync password.
- Under **Quick Send**, select a discovered or saved server, enter its File Sync password, and pick or drag-and-drop files onto the window.

### 3. Remote Desktop Client
- Open `zerocast.exe` → pick a server discovered via mDNS (or enter `ip:27800`) + its **Screen Sharing Password** → **Connect**.
- **Shortcuts during a remote session**:
  - `Ctrl + Alt + Shift`: Lock / unlock relative mouse mode (for 3D / FPS games).
  - `Ctrl + Alt + H`: Show / hide the floating top toolbar (HUD).
  - Drag and drop files into the remote session window to send them directly to the active File Explorer tab, Desktop, or the server's configured receive folder (default `%USERPROFILE%\Downloads\ZeroCast`).

### 4. OBS Studio Plugin (`ZeroCast Screen`)
1. In `zerocast.exe`, open **OBS Plugin** → click **Install / Update OBS Plugin** (or run `scripts\install-obs-plugin.ps1 -Release`).
2. Restart OBS Studio → in **Sources**, click `+` → choose **ZeroCast Screen**.
3. Pick a server from the mDNS list (or enter `ip:27800`), enter the **Screen Sharing Password**, and select a monitor.

### 5. Language & Theme
- Click **VI / EN** or the **Sun / Moon** icon at the bottom of the left sidebar, or open **Settings** to switch between **English / Tiếng Việt** and **Dark / Light / System**.

---

## Network Ports & Security

| Port / Protocol | Purpose | Encryption / Auth |
| :--- | :--- | :--- |
| `27800 / UDP` | QUIC control channel, auth, clipboard, file transfer & sync | TLS 1.3 + Ed25519 TOFU + mutual Argon2id PSK (separate Screen Sharing & File Sync passwords) |
| `27801 / UDP` | H.264/HEVC video, Opus audio, low-latency mouse/keyboard | ChaCha20-Poly1305 AEAD + optional XOR FEC |
| `5353 / UDP` | Local network device discovery | mDNS-SD (`_zerocast._udp.local.`) |

---

## License

Released under the [MIT License](LICENSE).
