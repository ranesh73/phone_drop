# Easydrop

A lightweight, standalone Windows desktop app built with **Rust + Tauri v2** that floats as a transparent, always-on-top frosted-glass orb for instant two-way file, photo, and text transfers between your laptop and phone over local Wi-Fi—no cloud, no accounts, no compression.

## Features

- **Floating Frosted-Glass Orb**: `84×84px` transparent, borderless, always-on-top widget with Apple-inspired glassmorphism, Dynamic Island morph animations, soft edge-snapping, and remembered position.
- **Two-Way Local Wi-Fi Transfer**:
  - **Laptop → Phone**: Drag and drop files, photos, or text/URLs onto the orb (or right-click → **Send Clipboard Text**).
  - **Phone → Laptop**: Scan the QR code to open the iOS 18-style dark-mode mobile web app and send text (auto-copied to clipboard) or multi-file uploads with live progress.
- **Security Hardened**:
  - Fresh 128-bit CSPRNG pairing token generated on every app start (header-only `X-PhoneDrop-Token` for `/api/*`).
  - Constant-time token comparison, dynamic `Host` header validation, and per-IP rate limiting on failed auth.
  - Streaming atomic uploads with no file-size cap (limited only by free disk space), duplicate filename auto-renaming (`name (1).ext`), filename sanitization, and `opener` allowlist for opening received files.
  - Strict CSP in `tauri.conf.json` with no inline scripts.
- **System Tray**: **Show / Hide Orb**, **Show QR Code**, **Open Received Folder**, **Regenerate Token**, **Mute Sounds**, and **Quit**.

## Prerequisites

- **Rust** (`rustup` + `cargo`, stable MSVC toolchain on Windows)
- **Visual Studio 2022 Build Tools** (C++ workload + Windows SDK)
- **Tauri CLI** (`cargo install tauri-cli` for `cargo tauri dev` / `cargo tauri build`)

## Running in Development

```powershell
cd src-tauri
cargo tauri dev
```

*(Without `tauri-cli`: `cargo run` inside `src-tauri/`.)*

## Building the Installer

```powershell
cd src-tauri
cargo tauri build --bundles nsis
```

The generated NSIS installer is written to:

```
src-tauri/target/release/bundle/nsis/
```

For example: `src-tauri/target/release/bundle/nsis/Easydrop_0.1.0_x64-setup.exe`.

## Notes

- **Windows Firewall**: On first launch, Windows Firewall will prompt for network access—allow **Private networks** so your phone can reach the laptop over local Wi-Fi.
- **Unsigned Installer**: The NSIS installer is not code-signed, so Windows SmartScreen will display a warning on first run. Choose **More info → Run anyway** if you trust the build.
- **Troubleshooting**: If the app exits immediately on launch, check `easydrop.log` in `%LOCALAPPDATA%\com.easydrop.app\` (for example when no port can be bound).
- **Data Locations**:
  - Config: `%APPDATA%\com.easydrop.app\easydrop_config.json`
  - Outgoing dropped files: `%LOCALAPPDATA%\com.easydrop.app\dropped_files`
  - Received files from phone: `Downloads\Easydrop` (falls back to `%LOCALAPPDATA%\com.easydrop.app\received` if unavailable)

## License

[MIT](LICENSE) © 2026 Ranesh Karthik B
