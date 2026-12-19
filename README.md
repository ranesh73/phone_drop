# Easy Drop (`phone_drop`)

A lightweight, standalone Windows desktop app built with **Rust + Tauri v2** that floats as a transparent, always-on-top frosted-glass orb for instant two-way file, photo, and text transfers between your laptop and phone over local Wi-Fi—no cloud, no accounts, no compression.

## Features

- **Floating Frosted-Glass Orb**: `52×52px` transparent, borderless, always-on-top widget with Apple-inspired glassmorphism, Dynamic Island morph animations, soft edge-snapping, and remembered position.
- **Two-Way Local Wi-Fi Transfer**:
  - **Laptop → Phone**: Drag and drop files, photos, or text/URLs onto the orb (or right-click → **Send Clipboard Text**).
  - **Phone → Laptop**: Scan the QR code to open the iOS 18-style dark-mode mobile web app and send text (auto-copied to clipboard) or multi-file uploads with live progress.
- **Security Hardened**:
  - Fresh 128-bit CSPRNG pairing token generated on every app start (header-only `X-PhoneDrop-Token` for `/api/*`).
  - Constant-time token comparison, dynamic `Host` header validation, and per-IP rate limiting on failed auth.
  - Streaming uploads with `500 MB` file cap, atomic duplicate filename auto-renaming (`name (1).ext`), filename sanitization, and `opener` allowlist for opening received files.
  - Strict CSP in `tauri.conf.json` with no inline scripts.
- **System Tray**: **Show / Hide Orb**, **Show QR Code**, **Open Received Folder**, **Regenerate Token**, **Mute Sounds**, and **Quit**.

## Prerequisites

- **Rust** (`rustup` + `cargo`, stable MSVC toolchain on Windows)
- **Visual Studio 2022 Build Tools** (C++ workload + Windows SDK)
- **Tauri CLI** (`cargo install tauri-cli` for `cargo tauri dev` / `cargo tauri build`; or run `cargo run` / `cargo build --release` directly inside `src-tauri/`)

## Running in Development

```powershell
cd src-tauri
cargo tauri dev
```
*(Without `tauri-cli`: `cargo run` inside `src-tauri/`.)*

## Building for Release

```powershell
cd src-tauri
cargo tauri build
```
*(Without `tauri-cli`: `cargo build --release` inside `src-tauri/` — outputs `src-tauri/target/release/phone_drop.exe`.)*

## License

[MIT](LICENSE) © 2026 Ranesh Karthik B
