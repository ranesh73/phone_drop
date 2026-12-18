#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use qrcode::render::svg;
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, DragDropEvent, Emitter, LogicalSize, Manager, State, WindowEvent};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use url::Url;

const BASE_PORT: u16 = 5055;
const MAX_FILE_BYTES: u64 = 500 * 1024 * 1024; // 500 MB
const MAX_TEXT_BYTES: usize = 100 * 1024; // 100 KB
const AUTH_MAX_FAILURES: u32 = 5;
const AUTH_WINDOW: Duration = Duration::from_secs(60);
const OPENABLE_EXTENSIONS: &[&str] = &[
    // Images (svg intentionally excluded)
    "png", "jpg", "jpeg", "webp", "gif", "heic", "bmp", "avif",
    // Documents & text (html, htm, macro-enabled Office, and zip intentionally excluded)
    "pdf", "txt", "csv", "md", "json",
    // Audio & video
    "mp3", "mp4", "mov", "wav",
    // Non-macro Office Open XML
    "docx", "xlsx", "pptx",
];

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum DropItem {
    File {
        id: u64,
        filename: String,
        size: u64,
        timestamp: u64,
    },
    Text {
        id: u64,
        content: String,
        timestamp: u64,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct AppConfig {
    first_run_done: bool,
    #[serde(default)]
    muted: bool,
    #[serde(default)]
    orb_center_x: Option<i32>,
    #[serde(default)]
    orb_center_y: Option<i32>,
}

struct SharedState {
    items: Vec<DropItem>,
    received_items: Vec<DropItem>,
    next_id: u64,
    drops_dir: PathBuf,
    received_dir: PathBuf,
    config_path: PathBuf,
    token: String,
    base_url: String,
    bound_port: u16,
    auth_failures: HashMap<IpAddr, (u32, Instant)>,
    is_first_run: bool,
    phone_connected_emitted: bool,
    muted: bool,
    orb_center_x: Option<i32>,
    orb_center_y: Option<i32>,
}

impl SharedState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        drops_dir: PathBuf,
        received_dir: PathBuf,
        config_path: PathBuf,
        token: String,
        base_url: String,
        bound_port: u16,
        is_first_run: bool,
        muted: bool,
        orb_center_x: Option<i32>,
        orb_center_y: Option<i32>,
    ) -> Self {
        Self {
            items: Vec::new(),
            received_items: Vec::new(),
            next_id: 1,
            drops_dir,
            received_dir,
            config_path,
            token,
            base_url,
            bound_port,
            auth_failures: HashMap::new(),
            is_first_run,
            phone_connected_emitted: false,
            muted,
            orb_center_x,
            orb_center_y,
        }
    }

    fn save_current_config(&self) {
        let cfg = AppConfig {
            first_run_done: true,
            muted: self.muted,
            orb_center_x: self.orb_center_x,
            orb_center_y: self.orb_center_y,
        };
        let _ = save_config(&self.config_path, &cfg);
    }

    fn find_received_file(&self, id: u64) -> Option<(String, PathBuf)> {
        let filename = self.received_items.iter().find_map(|item| match item {
            DropItem::File {
                id: item_id,
                filename,
                ..
            } if *item_id == id => Some(filename.clone()),
            _ => None,
        })?;
        let safe_name = sanitize_filename(&filename)?;
        let canon_dir = fs::canonicalize(&self.received_dir).ok()?;
        let canon_path = fs::canonicalize(canon_dir.join(&safe_name)).ok()?;
        if canon_path.is_file() && canon_path.starts_with(&canon_dir) {
            Some((safe_name, canon_path))
        } else {
            None
        }
    }

    fn full_url(&self) -> String {
        format!("{}/?token={}", self.base_url, self.token)
    }

    fn add_file(&mut self, filename: String, size: u64) {
        let id = self.next_id;
        self.next_id += 1;
        let timestamp = now_secs();
        self.items.insert(
            0,
            DropItem::File {
                id,
                filename,
                size,
                timestamp,
            },
        );
    }

    fn add_text(&mut self, content: String) {
        let id = self.next_id;
        self.next_id += 1;
        let timestamp = now_secs();
        self.items.insert(
            0,
            DropItem::Text {
                id,
                content,
                timestamp,
            },
        );
    }

    fn add_received_file(&mut self, filename: String, size: u64) {
        let id = self.next_id;
        self.next_id += 1;
        let timestamp = now_secs();
        self.received_items.insert(
            0,
            DropItem::File {
                id,
                filename,
                size,
                timestamp,
            },
        );
        self.received_items.truncate(10);
    }

    fn add_received_text(&mut self, content: String) {
        let id = self.next_id;
        self.next_id += 1;
        let timestamp = now_secs();
        self.received_items.insert(
            0,
            DropItem::Text {
                id,
                content,
                timestamp,
            },
        );
        self.received_items.truncate(10);
    }

    fn clear_all(&mut self) {
        self.items.clear();
        if let Ok(entries) = fs::read_dir(&self.drops_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

struct AppState(Arc<Mutex<SharedState>>);

#[derive(Clone, Serialize)]
struct UploadProgress {
    filename: String,
    percent: u8,
}

#[derive(Serialize)]
struct ServerInfo {
    url: String,
    qr_svg: String,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn generate_token() -> String {
    let mut bytes = [0u8; 16]; // 128 bits from OS CSPRNG
    getrandom::getrandom(&mut bytes).expect("OS CSPRNG failed while generating pairing token");
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn is_openable_extension(filename: &str) -> bool {
    if filename.contains(':') {
        return false;
    }
    let trimmed = filename.trim_end_matches(|c| c == '.' || c == ' ');
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(ext.as_deref(), Some(e) if OPENABLE_EXTENSIONS.contains(&e))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn load_or_create_config(config_path: &Path) -> (AppConfig, bool) {
    if let Ok(data) = fs::read_to_string(config_path) {
        if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&data) {
            let is_first = !cfg.first_run_done;
            if is_first {
                cfg.first_run_done = true;
                let _ = save_config(config_path, &cfg);
            }
            return (cfg, is_first);
        }
    }
    let cfg = AppConfig {
        first_run_done: true,
        muted: false,
        orb_center_x: None,
        orb_center_y: None,
    };
    let _ = save_config(config_path, &cfg);
    (cfg, true)
}

fn save_config(config_path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(cfg).unwrap_or_default();
    fs::write(config_path, json)
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn get_subdir(name: &str) -> PathBuf {
    let dir = exe_dir().join(name);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn is_reserved_windows_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_filename(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('/') || raw.contains('\\') {
        return None;
    }
    let cleaned = raw.replace(':', "_");
    let trimmed = cleaned.trim_end_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || is_reserved_windows_name(trimmed)
    {
        return None;
    }
    let base = Path::new(trimmed).file_name()?.to_str()?;
    if base != trimmed {
        return None;
    }
    Some(trimmed.to_string())
}

fn content_type_for_extension(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("heic") => "image/heic",
        Some("bmp") => "image/bmp",
        Some("avif") => "image/avif",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("md") | Some("csv") => "text/plain; charset=utf-8",
        Some("json") => "application/json",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

fn is_inline_image(filename: &str) -> bool {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "heic" | "bmp" | "avif")
    )
}

fn create_unique_file(dir: &Path, original_name: &str) -> Option<(String, PathBuf, File)> {
    let sanitized = sanitize_filename(original_name)?;
    let candidate = dir.join(&sanitized);
    if let Ok(f) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&candidate)
    {
        return Some((sanitized, candidate, f));
    }

    let stem = Path::new(&sanitized)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(&sanitized)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e))
        .unwrap_or_default();

    for i in 1..10000 {
        let name = format!("{} ({}){}", stem, i, ext);
        let path = dir.join(&name);
        if let Ok(f) = OpenOptions::new().write(true).create_new(true).open(&path) {
            return Some((name, path, f));
        }
    }
    None
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(
                    urlencoding::decode(v)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| v.to_string()),
                );
            }
        }
    }
    None
}

fn extract_header(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str().trim().to_string())
}

fn extract_token(request: &Request, url: &str, allow_query: bool) -> Option<String> {
    if let Some(tok) = extract_header(request, "X-PhoneDrop-Token") {
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    if allow_query {
        if let Some(tok) = extract_query_param(url, "token") {
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    None
}

fn is_valid_host(request: &Request, bound_port: u16) -> bool {
    let Some(host) = extract_header(request, "Host") else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    if host_lower == format!("localhost:{}", bound_port)
        || host_lower == format!("127.0.0.1:{}", bound_port)
        || host_lower == format!("[::1]:{}", bound_port)
    {
        return true;
    }
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (_name, ip) in ifaces {
            let expected = match ip {
                IpAddr::V4(v4) => format!("{}:{}", v4, bound_port),
                IpAddr::V6(v6) => format!("[{}]:{}", v6, bound_port),
            };
            if host_lower.eq_ignore_ascii_case(&expected) {
                return true;
            }
        }
    }
    false
}

fn client_ip(request: &Request) -> IpAddr {
    request
        .remote_addr()
        .map(SocketAddr::ip)
        .unwrap_or(IpAddr::from([127, 0, 0, 1]))
}

fn is_rate_limited(state: &Mutex<SharedState>, ip: IpAddr) -> bool {
    let mut guard = state.lock().unwrap();
    if let Some((count, window_start)) = guard.auth_failures.get(&ip).copied() {
        if window_start.elapsed() >= AUTH_WINDOW {
            guard.auth_failures.remove(&ip);
            false
        } else {
            count >= AUTH_MAX_FAILURES
        }
    } else {
        false
    }
}

fn record_auth_failure(state: &Mutex<SharedState>, ip: IpAddr) {
    let mut guard = state.lock().unwrap();
    let now = Instant::now();
    let entry = guard.auth_failures.entry(ip).or_insert((0, now));
    if now.duration_since(entry.1) >= AUTH_WINDOW {
        *entry = (1, now);
    } else {
        entry.0 = entry.0.saturating_add(1);
    }
}

fn clear_auth_failure(state: &Mutex<SharedState>, ip: IpAddr) {
    state.lock().unwrap().auth_failures.remove(&ip);
}

fn pick_best_lan_ip() -> String {
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        let mut best_192: Option<String> = None;
        let mut best_other: Option<String> = None;

        for (name, ip) in ifaces {
            if let IpAddr::V4(v4) = ip {
                if v4.is_loopback() || v4.is_link_local() || !v4.is_private() {
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if lower.contains("wsl")
                    || lower.contains("hyper-v")
                    || lower.contains("vethernet")
                    || lower.contains("virtualbox")
                    || lower.contains("vbox")
                    || lower.contains("vmware")
                    || lower.contains("docker")
                    || lower.contains("tailscale")
                    || lower.contains("zerotier")
                    || lower.contains("vpn")
                    || lower.contains("loopback")
                {
                    continue;
                }
                let s = v4.to_string();
                if v4.octets()[0] == 192 && v4.octets()[1] == 168 {
                    if best_192.is_none() {
                        best_192 = Some(s);
                    }
                } else if best_other.is_none() {
                    best_other = Some(s);
                }
            }
        }

        if let Some(ip) = best_192.or(best_other) {
            return ip;
        }
    }

    local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn bind_server() -> Option<(Server, u16)> {
    for port in BASE_PORT..=(BASE_PORT + 10) {
        if let Ok(server) = Server::http(format!("0.0.0.0:{}", port)) {
            return Some((server, port));
        }
    }
    if let Ok(server) = Server::http("0.0.0.0:0") {
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .unwrap_or(BASE_PORT);
        return Some((server, port));
    }
    None
}

fn start_web_server(server: Server, state: Arc<Mutex<SharedState>>, app: AppHandle) {
    thread::spawn(move || {
        for request in server.incoming_requests() {
            let state = Arc::clone(&state);
            let app = app.clone();
            thread::spawn(move || {
                handle_http_request(request, state, app);
            });
        }
    });
}

fn handle_http_request(mut request: Request, state: Arc<Mutex<SharedState>>, app: AppHandle) {
            let url = request.url().to_string();
            let path_only = url.split('?').next().unwrap_or(&url);
            let method = request.method().clone();
            let remote_ip = client_ip(&request);

            // Validate Host header against all current local interface IPs, localhost, and 127.0.0.1
            let bound_port = state.lock().unwrap().bound_port;
            if !is_valid_host(&request, bound_port) {
                let _ = request.respond(
                    Response::from_string("Forbidden: invalid Host header")
                        .with_status_code(StatusCode(403)),
                );
                return;
            }

            // Per-IP rate limiting on failed authentication attempts
            if is_rate_limited(&state, remote_ip) {
                let retry_after = Header::from_bytes("Retry-After", "60").unwrap();
                let _ = request.respond(
                    Response::from_string("Too Many Requests: please wait before retrying")
                        .with_header(retry_after)
                        .with_status_code(StatusCode(429)),
                );
                return;
            }

            // Allow ?token= only on GET / (pairing QR/link) and GET /file/<name> (browser downloads/thumbnails).
            // All /api/* endpoints strictly require the X-PhoneDrop-Token header.
            let allow_query_token =
                method == Method::Get && (path_only == "/" || path_only.starts_with("/file/"));

            let expected_token = state.lock().unwrap().token.clone();
            let provided_token = extract_token(&request, &url, allow_query_token);
            let authorized = provided_token
                .as_deref()
                .map(|t| constant_time_eq(t.as_bytes(), expected_token.as_bytes()))
                .unwrap_or(false);

            if !authorized {
                record_auth_failure(&state, remote_ip);
                let _ = request.respond(
                    Response::from_string("Unauthorized: missing or invalid pairing token")
                        .with_status_code(StatusCode(401)),
                );
                return;
            }
            clear_auth_failure(&state, remote_ip);

            match (method, path_only) {
                (Method::Get, "/") => {
                    {
                        let mut guard = state.lock().unwrap();
                        if !guard.phone_connected_emitted {
                            guard.phone_connected_emitted = true;
                            let _ = app.emit("phone-connected", ());
                        }
                    }
                    let html = build_mobile_html();
                    let header =
                        Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
                    let _ = request.respond(Response::from_string(html).with_header(header));
                }
                (Method::Get, "/api/items") => {
                    let json = {
                        let guard = state.lock().unwrap();
                        serde_json::to_string(&guard.items).unwrap_or_else(|_| "[]".to_string())
                    };
                    let header =
                        Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                            .unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                }
                (Method::Post, "/api/clear") => {
                    {
                        let mut guard = state.lock().unwrap();
                        guard.clear_all();
                    }
                    let header =
                        Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                            .unwrap();
                    let _ =
                        request.respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
                }
                (Method::Post, "/api/upload-text") => {
                    let mut body = String::new();
                    let _ = request
                        .as_reader()
                        .take(MAX_TEXT_BYTES as u64)
                        .read_to_string(&mut body);

                    let mut text = if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body)
                    {
                        val.get("text")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or(body)
                    } else {
                        body
                    };

                    if text.len() > MAX_TEXT_BYTES {
                        text.truncate(MAX_TEXT_BYTES);
                    }

                    if !text.trim().is_empty() {
                        if let Ok(mut clipboard) = arboard::Clipboard::new() {
                            let _ = clipboard.set_text(text.clone());
                        }
                        state.lock().unwrap().add_received_text(text);
                        let _ = app.emit("drop-received", "text");
                    }

                    let header =
                        Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                            .unwrap();
                    let _ =
                        request.respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
                }
                (Method::Post, "/api/upload-file") => {
                    let header_name = request
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("X-Filename"))
                        .map(|h| {
                            let raw = h.value.as_str();
                            urlencoding::decode(raw)
                                .map(|s| s.into_owned())
                                .unwrap_or_else(|_| raw.to_string())
                        });

                    let content_length: Option<u64> = request
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("Content-Length"))
                        .and_then(|h| h.value.as_str().trim().parse::<u64>().ok());

                    let raw_name = extract_query_param(&url, "name")
                        .or(header_name)
                        .unwrap_or_else(|| format!("upload_{}.bin", now_secs()));

                    let received_dir = state.lock().unwrap().received_dir.clone();
                    let Some((dest_name, dest_path, mut file)) =
                        create_unique_file(&received_dir, &raw_name)
                    else {
                        let _ = request.respond(
                            Response::from_string("Invalid filename")
                                .with_status_code(StatusCode(400)),
                        );
                        return;
                    };

                    let mut buf = [0u8; 65536];
                    let mut total: u64 = 0;
                    let mut too_large = false;
                    let mut io_err = false;
                    let mut last_emit = Instant::now();
                    let reader = request.as_reader();

                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                total += n as u64;
                                if total > MAX_FILE_BYTES {
                                    too_large = true;
                                    break;
                                }
                                if file.write_all(&buf[..n]).is_err() {
                                    io_err = true;
                                    break;
                                }
                                if last_emit.elapsed().as_millis() >= 80 {
                                    let percent = content_length
                                        .filter(|&len| len > 0)
                                        .map(|len| ((total * 100) / len).min(99) as u8)
                                        .unwrap_or(50);
                                    let _ = app.emit(
                                        "upload-progress",
                                        UploadProgress {
                                            filename: dest_name.clone(),
                                            percent,
                                        },
                                    );
                                    last_emit = Instant::now();
                                }
                            }
                            Err(_) => {
                                io_err = true;
                                break;
                            }
                        }
                    }

                    if too_large {
                        drop(file);
                        let _ = fs::remove_file(&dest_path);
                        let _ = request.respond(
                            Response::from_string("File exceeds 500 MB limit")
                                .with_status_code(StatusCode(413)),
                        );
                        return;
                    }

                    if io_err {
                        drop(file);
                        let _ = fs::remove_file(&dest_path);
                        let _ = request.respond(
                            Response::from_string("Upload failed")
                                .with_status_code(StatusCode(500)),
                        );
                        return;
                    }

                    state.lock().unwrap().add_received_file(dest_name.clone(), total);
                    let _ = app.emit("upload-complete", dest_name);
                    let _ = app.emit("drop-received", "file");
                    let header =
                        Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                            .unwrap();
                    let _ =
                        request.respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
                }
                (Method::Get, path) if path.starts_with("/file/") => {
                    let encoded = &path["/file/".len()..];
                    let decoded = urlencoding::decode(encoded)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| encoded.to_string());

                    let Some(safe_name) = sanitize_filename(&decoded) else {
                        let _ = request.respond(
                            Response::from_string("Not Found").with_status_code(StatusCode(404)),
                        );
                        return;
                    };

                    let file_path = state.lock().unwrap().drops_dir.join(&safe_name);
                    if file_path.is_file() {
                        if let Ok(file) = File::open(&file_path) {
                            let want_inline =
                                extract_query_param(&url, "inline").as_deref() == Some("1")
                                    && is_inline_image(&safe_name);
                            let disp_kind = if want_inline { "inline" } else { "attachment" };
                            let disp = format!(
                                "{}; filename=\"{}\"",
                                disp_kind,
                                safe_name.replace('"', "_")
                            );
                            let ctype = content_type_for_extension(&safe_name);
                            let mut resp = Response::from_file(file)
                                .with_header(Header::from_bytes("Content-Type", ctype).unwrap())
                                .with_header(
                                    Header::from_bytes("Content-Disposition", disp.as_bytes())
                                        .unwrap(),
                                )
                                .with_header(
                                    Header::from_bytes("X-Content-Type-Options", "nosniff")
                                        .unwrap(),
                                );
                            if want_inline {
                                resp = resp.with_header(
                                    Header::from_bytes("Content-Security-Policy", "sandbox")
                                        .unwrap(),
                                );
                            }
                            let _ = request.respond(resp);
                            return;
                        }
                    }
                    let _ = request.respond(
                        Response::from_string("Not Found").with_status_code(StatusCode(404)),
                    );
                }
                _ => {
                    let _ = request.respond(
                        Response::from_string("Not Found").with_status_code(StatusCode(404)),
                    );
                }
            }
}

fn build_mobile_html() -> &'static str {
    r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no, viewport-fit=cover">
<title>Easy Drop</title>
<style>
  :root {
    --bg: #000000;
    --drop-zone: #141416;
    --surface: #1C1C1E;
    --input-pill: #2C2C2E;
    --hairline: rgba(255, 255, 255, 0.08);
    --text: #FFFFFF;
    --secondary: rgba(235, 235, 245, 0.6);
    --muted: rgba(235, 235, 245, 0.4);
    --green: #30D158;
    --blue: #0A84FF;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; -webkit-tap-highlight-color: transparent; }
  html, body {
    height: 100%;
    background: var(--bg);
    color: var(--text);
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "SF Pro Display", "Inter", system-ui, sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  body {
    display: flex;
    flex-direction: column;
    height: 100dvh;
    max-width: 480px;
    margin: 0 auto;
    padding: 16px 20px calc(14px + env(safe-area-inset-bottom, 0px));
    gap: 14px;
    overflow: hidden;
  }
  header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    flex-shrink: 0;
  }
  h1 {
    font-size: 24px;
    font-weight: 700;
    letter-spacing: -0.025em;
    color: var(--text);
  }
  .status-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--green);
  }
  .banner {
    display: none;
    background: var(--surface);
    border: 0.5px solid #FF453A;
    color: #FF453A;
    padding: 10px 12px;
    border-radius: 12px;
    font-size: 13px;
    flex-shrink: 0;
  }
  .banner.show { display: block; }
  .section-head {
    display: flex;
    justify-content: space-between;
    align-items: center;
    flex-shrink: 0;
  }
  .section-label {
    font-size: 15px;
    font-weight: 600;
    color: var(--text);
  }
  .clear-btn {
    background: none;
    border: none;
    color: var(--muted);
    font-size: 15px;
    font-weight: 400;
    cursor: pointer;
    padding: 2px 0;
  }
  .clear-btn:active { opacity: 0.6; }
  .feed {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .empty-zone {
    flex: 1;
    background: var(--drop-zone);
    border: 0.5px solid var(--hairline);
    border-radius: 16px;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 10px;
    color: var(--muted);
    font-size: 15px;
  }
  .drop-row {
    height: 72px;
    min-height: 72px;
    background: var(--surface);
    border: 0.5px solid var(--hairline);
    border-radius: 14px;
    padding: 0 12px;
    display: flex;
    align-items: center;
    gap: 12px;
  }
  .tile {
    width: 48px;
    height: 48px;
    border-radius: 10px;
    background: var(--input-pill);
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    overflow: hidden;
    color: var(--secondary);
  }
  .tile img {
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .row-text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .row-title {
    font-size: 15px;
    font-weight: 600;
    color: var(--text);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .row-sub {
    font-size: 13px;
    color: var(--secondary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .action-pill {
    width: 64px;
    height: 32px;
    border-radius: 999px;
    background: rgba(10, 132, 255, 0.16);
    color: var(--blue);
    font-size: 14px;
    font-weight: 600;
    border: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    text-decoration: none;
    cursor: pointer;
    flex-shrink: 0;
  }
  .action-pill:active { opacity: 0.65; }
  .composer {
    display: flex;
    flex-direction: column;
    gap: 10px;
    flex-shrink: 0;
  }
  .input-pill {
    height: 44px;
    background: var(--input-pill);
    border: 0.5px solid var(--hairline);
    border-radius: 22px;
    padding: 0 6px 0 16px;
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .input-pill input {
    flex: 1;
    background: transparent;
    border: none;
    outline: none;
    color: var(--text);
    font-family: inherit;
    font-size: 15px;
  }
  .input-pill input::placeholder { color: var(--muted); }
  .send-circle {
    width: 32px;
    height: 32px;
    border-radius: 50%;
    background: var(--blue);
    color: #FFFFFF;
    border: none;
    display: flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    flex-shrink: 0;
  }
  .send-circle:active { opacity: 0.75; }
  .bottom-btn {
    position: relative;
    height: 48px;
    width: 100%;
    background: var(--surface);
    border: 0.5px solid var(--hairline);
    border-radius: 14px;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    color: var(--text);
    font-size: 15px;
    font-weight: 600;
    cursor: pointer;
    overflow: hidden;
    transition: border-radius 0.2s ease;
  }
  .bottom-btn.uploading {
    border-radius: 24px;
  }
  .bottom-fill {
    position: absolute;
    left: 0;
    top: 0;
    bottom: 0;
    width: 0%;
    background: var(--green);
    transition: width 0.2s linear;
    z-index: 0;
  }
  .bottom-label {
    position: relative;
    z-index: 1;
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  input[type="file"] { display: none; }
</style>
</head>
<body>
  <header>
    <h1>Easy Drop</h1>
    <div class="status-dot"></div>
  </header>

  <div id="connBanner" class="banner">Can't reach PC — please re-scan the QR code.</div>

  <div class="section-head">
    <span class="section-label">From Laptop</span>
    <button class="clear-btn" id="clearBtn" onclick="clearAll()">Clear</button>
  </div>

  <div id="feed" class="feed">
    <div class="empty-zone">
      <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="M7 10l5 5 5-5"/><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/></svg>
      <span>Waiting for drops...</span>
    </div>
  </div>

  <div class="composer">
    <div class="input-pill">
      <input type="text" id="sendText" placeholder="Type or paste text..." onkeydown="if(event.key==='Enter')sendTextToLaptop()" />
      <button class="send-circle" onclick="sendTextToLaptop()" aria-label="Send">
        <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M12 19V5"/><path d="M5 12l7-7 7 7"/></svg>
      </button>
    </div>

    <label class="bottom-btn" id="bottomBtn">
      <div class="bottom-fill" id="bottomFill"></div>
      <span class="bottom-label" id="bottomLabel">
        <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#30D158" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48"/></svg>
        <span>Photos or Files</span>
      </span>
      <input type="file" id="fileInput" multiple onchange="uploadFiles(this)">
    </label>
  </div>

<script>
  const params = new URLSearchParams(window.location.search);
  const urlToken = params.get("token");
  if (urlToken) {
    localStorage.setItem("phone_drop_token", urlToken);
    history.replaceState(null, "", window.location.pathname);
  }
  const authToken = localStorage.getItem("phone_drop_token") || "";

  function authHeaders(extra = {}) {
    return Object.assign({ "X-PhoneDrop-Token": authToken }, extra);
  }
  function showBanner(msg) {
    const b = document.getElementById("connBanner");
    b.textContent = msg;
    b.classList.add("show");
  }
  function hideBanner() {
    document.getElementById("connBanner").classList.remove("show");
  }

  let lastJson = "";
  let sentTimer = null;
  let pollTimer = null;

  function stopPolling() {
    if (pollTimer !== null) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function formatBytes(bytes) {
    if (bytes < 1024) return bytes + " B";
    if (bytes < 1048576) return (bytes / 1024).toFixed(1) + " KB";
    return (bytes / 1048576).toFixed(1) + " MB";
  }
  function escapeHtml(str) {
    return str.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }
  function isImage(name) {
    return /\.(png|jpe?g|webp|gif|heic)$/i.test(name);
  }

  function showSentState() {
    const btn = document.getElementById("bottomBtn");
    const fill = document.getElementById("bottomFill");
    const label = document.getElementById("bottomLabel");
    btn.classList.remove("uploading");
    fill.style.width = "0%";
    label.innerHTML = '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#30D158" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg><span>Sent</span>';
    if (sentTimer) clearTimeout(sentTimer);
    sentTimer = setTimeout(() => {
      label.innerHTML = '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#30D158" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48"/></svg><span>Photos or Files</span>';
    }, 2000);
  }

  async function sendTextToLaptop() {
    const input = document.getElementById("sendText");
    const text = input.value;
    if (!text.trim()) return;
    try {
      const res = await fetch("/api/upload-text", {
        method: "POST",
        headers: authHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify({ text })
      });
      if (res.status === 401 || res.status === 429) {
        stopPolling();
        showBanner(res.status === 429
          ? "Too many attempts — please wait 60s and re-scan the QR code."
          : "Session expired — please re-scan the QR code.");
        return;
      }
      if (res.ok) {
        hideBanner();
        input.value = "";
        showSentState();
      }
    } catch {
      showBanner("Can't reach PC — please re-scan the QR code.");
    }
  }

  function uploadSingleFile(file, onProgress) {
    return new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest();
      xhr.open("POST", "/api/upload-file?name=" + encodeURIComponent(file.name));
      xhr.setRequestHeader("X-PhoneDrop-Token", authToken);
      xhr.upload.onprogress = (e) => {
        if (e.lengthComputable) onProgress(e.loaded, e.total);
      };
      xhr.onload = () => {
        if (xhr.status === 401) reject("401");
        else if (xhr.status >= 200 && xhr.status < 300) resolve();
        else reject("err");
      };
      xhr.onerror = () => reject("net");
      xhr.send(file);
    });
  }

  async function uploadFiles(input) {
    const files = Array.from(input.files || []);
    if (!files.length) return;
    const btn = document.getElementById("bottomBtn");
    const fill = document.getElementById("bottomFill");
    const label = document.getElementById("bottomLabel");

    btn.classList.add("uploading");
    const totalBytes = files.reduce((s, f) => s + f.size, 0) || 1;
    let uploadedBefore = 0;

    try {
      for (let i = 0; i < files.length; i++) {
        const f = files[i];
        await uploadSingleFile(f, (loaded) => {
          const pct = Math.min(99, Math.round(((uploadedBefore + loaded) / totalBytes) * 100));
          fill.style.width = pct + "%";
          label.textContent = files.length > 1
            ? `Uploading ${files.length} items · ${pct}%`
            : `Uploading · ${pct}%`;
        });
        uploadedBefore += f.size;
      }
      hideBanner();
      fill.style.width = "100%";
      setTimeout(() => showSentState(), 180);
    } catch (err) {
      btn.classList.remove("uploading");
      fill.style.width = "0%";
      label.innerHTML = '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#30D158" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48"/></svg><span>Photos or Files</span>';
      if (err === "401") stopPolling();
      showBanner(err === "401"
        ? "Session expired — please re-scan the QR code."
        : "Can't reach PC — please re-scan the QR code.");
    }
    input.value = "";
  }

  async function copyText(btn, text) {
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      const ta = document.createElement("textarea");
      ta.value = text;
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      document.body.removeChild(ta);
    }
    btn.textContent = "Copied";
    setTimeout(() => { btn.textContent = "Copy"; }, 1400);
  }

  async function clearAll() {
    try {
      const res = await fetch("/api/clear", { method: "POST", headers: authHeaders() });
      if (res.status === 401 || res.status === 429) {
        stopPolling();
        showBanner(res.status === 429
          ? "Too many attempts — please wait 60s and re-scan the QR code."
          : "Session expired — please re-scan the QR code.");
        return;
      }
      fetchItems();
    } catch {
      showBanner("Can't reach PC — please re-scan the QR code.");
    }
  }

  function fileTile(name, url) {
    if (isImage(name)) {
      return `<div class="tile"><img src="${url}&inline=1" alt=""></div>`;
    }
    return '<div class="tile"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/></svg></div>';
  }

  async function fetchItems() {
    try {
      const res = await fetch("/api/items", { headers: authHeaders() });
      if (res.status === 401 || res.status === 429) {
        stopPolling();
        showBanner(res.status === 429
          ? "Too many attempts — please wait 60s and re-scan the QR code."
          : "Session expired — please re-scan the QR code.");
        return;
      }
      hideBanner();
      const text = await res.text();
      if (text === lastJson) return;
      lastJson = text;
      const items = JSON.parse(text);
      const feed = document.getElementById("feed");
      if (!items.length) {
        feed.innerHTML = '<div class="empty-zone"><svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3v12"/><path d="M7 10l5 5 5-5"/><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/></svg><span>Waiting for drops...</span></div>';
        return;
      }
      feed.innerHTML = "";
      for (const item of items) {
        const row = document.createElement("div");
        row.className = "drop-row";
        if (item.kind === "file") {
          const url = "/file/" + encodeURIComponent(item.filename) + "?token=" + encodeURIComponent(authToken);
          const ext = item.filename.includes(".") ? item.filename.split(".").pop().toUpperCase() : "";
          const sub = ext === "PDF" ? `PDF · ${formatBytes(item.size)}` : formatBytes(item.size);
          row.innerHTML = `
            ${fileTile(item.filename, url)}
            <div class="row-text">
              <div class="row-title">${escapeHtml(item.filename)}</div>
              <div class="row-sub">${sub}</div>
            </div>
            <a class="action-pill" href="${url}" download>Save</a>
          `;
        } else {
          let title = item.content;
          let sub = "Text";
          if (/^https?:\/\//i.test(item.content.trim())) {
            try {
              const u = new URL(item.content.trim());
              sub = u.hostname.replace(/^www\./, "");
            } catch {}
          }
          row.innerHTML = `
            <div class="tile"><svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"/><path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"/></svg></div>
            <div class="row-text">
              <div class="row-title">${escapeHtml(title)}</div>
              <div class="row-sub">${escapeHtml(sub)}</div>
            </div>
          `;
          const btn = document.createElement("button");
          btn.className = "action-pill";
          btn.textContent = "Copy";
          btn.onclick = () => copyText(btn, item.content);
          row.appendChild(btn);
        }
        feed.appendChild(row);
      }
    } catch {
      showBanner("Can't reach PC — please re-scan the QR code.");
    }
  }
  fetchItems();
  pollTimer = setInterval(fetchItems, 1500);
</script>
</body>
</html>"##
}

fn build_server_info(url: &str) -> ServerInfo {
    let qr_svg = QrCode::new(url.as_bytes())
        .map(|code| {
            code.render::<svg::Color>()
                .min_dimensions(180, 180)
                .quiet_zone(false)
                .dark_color(svg::Color("#111111"))
                .light_color(svg::Color("#ffffff"))
                .build()
        })
        .unwrap_or_default();
    ServerInfo {
        url: url.to_string(),
        qr_svg,
    }
}

#[tauri::command]
fn send_text(app: AppHandle, state: State<AppState>, text: String) -> bool {
    let mut trimmed = text;
    if trimmed.len() > MAX_TEXT_BYTES {
        trimmed.truncate(MAX_TEXT_BYTES);
    }
    if !trimmed.trim().is_empty() {
        state.0.lock().unwrap().add_text(trimmed);
        let _ = app.emit("drop-sent", "text");
        return true;
    }
    false
}

#[tauri::command]
fn send_clipboard_text(app: AppHandle, state: State<AppState>) -> bool {
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        if let Ok(mut text) = clipboard.get_text() {
            if text.len() > MAX_TEXT_BYTES {
                text.truncate(MAX_TEXT_BYTES);
            }
            if !text.trim().is_empty() {
                state.0.lock().unwrap().add_text(text);
                let _ = app.emit("drop-sent", "text");
                return true;
            }
        }
    }
    false
}

#[tauri::command]
fn get_server_info(state: State<AppState>) -> ServerInfo {
    let url = state.0.lock().unwrap().full_url();
    build_server_info(&url)
}

#[tauri::command]
fn regenerate_token(state: State<AppState>) -> ServerInfo {
    let mut guard = state.0.lock().unwrap();
    guard.token = generate_token();
    guard.phone_connected_emitted = false;
    guard.auth_failures.clear();
    guard.save_current_config();
    let url = guard.full_url();
    build_server_info(&url)
}

#[tauri::command]
fn take_first_run(state: State<AppState>) -> bool {
    let mut guard = state.0.lock().unwrap();
    let first = guard.is_first_run;
    guard.is_first_run = false;
    first
}

#[tauri::command]
fn open_received_folder(state: State<AppState>) {
    let dir = state.0.lock().unwrap().received_dir.clone();
    let _ = Command::new("explorer").arg(dir).spawn();
}

#[tauri::command]
fn clear_all_drops(state: State<AppState>) {
    state.0.lock().unwrap().clear_all();
}

#[cfg(target_os = "windows")]
extern "system" {
    fn SetWindowPos(
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        u_flags: u32,
    ) -> i32;
}

#[tauri::command]
fn set_window_size(app: AppHandle, state: State<AppState>, width: f64, height: f64) {
    if let Some(win) = app.get_webview_window("main") {
        let scale = win.scale_factor().unwrap_or(1.0);
        let new_w = (width * scale).round() as i32;
        let new_h = (height * scale).round() as i32;
        let is_orb_target = width <= 90.0 && height <= 90.0;

        let (center_x, center_y) = {
            let mut guard = state.0.lock().unwrap();
            let current_center = win
                .outer_position()
                .ok()
                .zip(win.outer_size().ok())
                .map(|(p, s)| (p.x + (s.width as i32) / 2, p.y + (s.height as i32) / 2));

            if is_orb_target {
                // Always restore the orb cleanly back to its exact dragged/snapped center
                match (guard.orb_center_x, guard.orb_center_y) {
                    (Some(ox), Some(oy)) => (ox as f64, oy as f64),
                    _ => current_center
                        .map(|(x, y)| (x as f64, y as f64))
                        .unwrap_or((0.0, 0.0)),
                }
            } else {
                // Before opening a popover from orb size, record the orb's live center
                if let (Some((cx, cy)), Ok(old_size)) = (current_center, win.outer_size()) {
                    let old_logical_w = old_size.width as f64 / scale;
                    if old_logical_w <= 90.0 {
                        guard.orb_center_x = Some(cx);
                        guard.orb_center_y = Some(cy);
                    }
                }
                match (guard.orb_center_x, guard.orb_center_y) {
                    (Some(ox), Some(oy)) => (ox as f64, oy as f64),
                    _ => current_center
                        .map(|(x, y)| (x as f64, y as f64))
                        .unwrap_or((0.0, 0.0)),
                }
            }
        };

        let mut new_x = (center_x - (new_w as f64) / 2.0).round() as i32;
        let mut new_y = (center_y - (new_h as f64) / 2.0).round() as i32;

        // Clamp inside the monitor's work area with a 14px margin so popovers never clip off-screen
        if let Ok(Some(monitor)) = win.current_monitor().or_else(|_| win.primary_monitor()) {
            let wa = monitor.work_area();
            let margin = (14.0 * scale).round() as i32;
            let min_x = wa.position.x + margin;
            let min_y = wa.position.y + margin;
            let max_x = (wa.position.x + wa.size.width as i32 - new_w - margin).max(min_x);
            let max_y = (wa.position.y + wa.size.height as i32 - new_h - margin).max(min_y);
            new_x = new_x.clamp(min_x, max_x);
            new_y = new_y.clamp(min_y, max_y);
        }

        #[cfg(target_os = "windows")]
        if let Ok(hwnd) = win.hwnd() {
            const SWP_NOZORDER: u32 = 0x0004;
            const SWP_NOACTIVATE: u32 = 0x0010;
            unsafe {
                SetWindowPos(
                    hwnd.0 as isize,
                    0,
                    new_x,
                    new_y,
                    new_w,
                    new_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            return;
        }

        let _ = win.set_size(LogicalSize::new(width, height));
        let _ = win.set_position(tauri::PhysicalPosition::new(new_x, new_y));
    }
}

#[tauri::command]
fn get_received_items(state: State<AppState>) -> Vec<DropItem> {
    state.0.lock().unwrap().received_items.clone()
}

#[tauri::command]
fn open_received_file(state: State<AppState>, id: u64) {
    let found = state.0.lock().unwrap().find_received_file(id);
    let Some((safe_name, canon_path)) = found else {
        return;
    };
    // Strictly allowlist safe file extensions for launching
    if !is_openable_extension(&safe_name) {
        return;
    }
    let _ = opener::open(&canon_path);
}

#[tauri::command]
fn reveal_received_file(state: State<AppState>, id: u64) {
    let found = state.0.lock().unwrap().find_received_file(id);
    let Some((_safe_name, canon_path)) = found else {
        return;
    };
    let _ = opener::reveal(&canon_path);
}

#[tauri::command]
fn copy_text_to_clipboard(text: String) {
    let mut capped = text;
    if capped.len() > MAX_TEXT_BYTES {
        capped.truncate(MAX_TEXT_BYTES);
    }
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let _ = clipboard.set_text(capped);
    }
}

#[tauri::command]
fn open_url(url: String) {
    let Ok(parsed) = Url::parse(url.trim()) else {
        return;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return;
    }
    let _ = opener::open_browser(parsed.as_str());
}

#[tauri::command]
fn remove_received_item(state: State<AppState>, id: u64) {
    state
        .0
        .lock()
        .unwrap()
        .received_items
        .retain(|item| match item {
            DropItem::File { id: item_id, .. } | DropItem::Text { id: item_id, .. } => {
                *item_id != id
            }
        });
}

#[tauri::command]
fn copy_received_file_path(state: State<AppState>, id: u64) {
    let found = state.0.lock().unwrap().find_received_file(id);
    let Some((_safe_name, canon_path)) = found else {
        return;
    };
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let _ = clipboard.set_text(canon_path.to_string_lossy().to_string());
    }
}

#[tauri::command]
fn get_received_thumbnail(state: State<AppState>, filename: String) -> Option<String> {
    let safe_name = sanitize_filename(&filename)?;
    let path = state.0.lock().unwrap().received_dir.join(&safe_name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return None,
    };
    let meta = fs::metadata(&path).ok()?;
    if meta.len() > 15 * 1024 * 1024 {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(((bytes.len() + 2) / 3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        b64.push(TABLE[b0 >> 2] as char);
        b64.push(TABLE[((b0 & 3) << 4) | (b1 >> 4)] as char);
        b64.push(if chunk.len() > 1 { TABLE[((b1 & 15) << 2) | (b2 >> 6)] as char } else { '=' });
        b64.push(if chunk.len() > 2 { TABLE[b2 & 63] as char } else { '=' });
    }
    Some(format!("data:{};base64,{}", mime, b64))
}

#[tauri::command]
fn snap_to_edge(app: AppHandle, state: State<AppState>) {
    if let Some(win) = app.get_webview_window("main") {
        let scale = win.scale_factor().unwrap_or(1.0);
        if let (Ok(Some(monitor)), Ok(pos), Ok(size)) =
            (win.current_monitor(), win.outer_position(), win.outer_size())
        {
            let mon_pos = monitor.position();
            let mon_size = monitor.size();
            let threshold = (28.0 * scale).round() as i32;
            let margin = (12.0 * scale).round() as i32;

            let left_edge = mon_pos.x;
            let right_edge = mon_pos.x + mon_size.width as i32;
            let win_right = pos.x + size.width as i32;

            let mut new_x = pos.x;
            if (pos.x - left_edge).abs() <= threshold {
                new_x = left_edge + margin;
            } else if (right_edge - win_right).abs() <= threshold {
                new_x = right_edge - size.width as i32 - margin;
            }
            if new_x != pos.x {
                let _ = win.set_position(tauri::PhysicalPosition::new(new_x, pos.y));
            }
            let cx = new_x + (size.width as i32) / 2;
            let cy = pos.y + (size.height as i32) / 2;
            let mut guard = state.0.lock().unwrap();
            guard.orb_center_x = Some(cx);
            guard.orb_center_y = Some(cy);
            guard.save_current_config();
        }
    }
}

#[tauri::command]
fn is_muted(state: State<AppState>) -> bool {
    state.0.lock().unwrap().muted
}

#[tauri::command]
fn set_muted(app: AppHandle, state: State<AppState>, muted: bool) {
    let mut guard = state.0.lock().unwrap();
    guard.muted = muted;
    guard.save_current_config();
    drop(guard);
    let _ = app.emit("mute-changed", muted);
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

fn main() {
    let drops_dir = get_subdir("dropped_files");
    let received_dir = get_subdir("received_from_phone");
    let config_path = exe_dir().join("phone_drop_config.json");
    let (cfg, is_first_run) = load_or_create_config(&config_path);

    let (server, bound_port) = bind_server().expect("failed to bind local HTTP server");
    let lan_ip = pick_best_lan_ip();
    let base_url = format!("http://{}:{}", lan_ip, bound_port);
    // Always regenerate a fresh 128-bit CSPRNG pairing token on every app start
    let startup_token = generate_token();

    let initial_muted = cfg.muted;
    let shared = Arc::new(Mutex::new(SharedState::new(
        drops_dir,
        received_dir,
        config_path,
        startup_token,
        base_url,
        bound_port,
        is_first_run,
        initial_muted,
        cfg.orb_center_x,
        cfg.orb_center_y,
    )));
    let shared_for_server = Arc::clone(&shared);
    let shared_for_drop = Arc::clone(&shared);
    let shared_for_tray = Arc::clone(&shared);

    tauri::Builder::default()
        .manage(AppState(shared))
        .invoke_handler(tauri::generate_handler![
            send_text,
            send_clipboard_text,
            get_server_info,
            regenerate_token,
            take_first_run,
            open_received_folder,
            clear_all_drops,
            set_window_size,
            get_received_items,
            open_received_file,
            reveal_received_file,
            copy_text_to_clipboard,
            open_url,
            remove_received_item,
            copy_received_file_path,
            get_received_thumbnail,
            snap_to_edge,
            is_muted,
            set_muted,
            quit_app
        ])
        .setup(move |app| {
            if let Some(win) = app.get_webview_window("main") {
                let scale = win.scale_factor().unwrap_or(1.0);
                if let (Ok(Some(monitor)), Ok(size)) = (win.primary_monitor(), win.outer_size()) {
                    let mon_pos = monitor.position();
                    let mon_size = monitor.size();
                    let margin = (12.0 * scale).round() as i32;
                    let mut guard = shared_for_server.lock().unwrap();
                    let (cx, cy) = match (guard.orb_center_x, guard.orb_center_y) {
                        (Some(x), Some(y)) => (
                            x.clamp(mon_pos.x + (size.width as i32) / 2, mon_pos.x + mon_size.width as i32 - (size.width as i32) / 2),
                            y.clamp(mon_pos.y + (size.height as i32) / 2, mon_pos.y + mon_size.height as i32 - (size.height as i32) / 2),
                        ),
                        _ => {
                            let default_cx = mon_pos.x + mon_size.width as i32 - (size.width as i32) / 2 - margin;
                            let default_cy = mon_pos.y + (mon_size.height as i32) / 2;
                            guard.orb_center_x = Some(default_cx);
                            guard.orb_center_y = Some(default_cy);
                            guard.save_current_config();
                            (default_cx, default_cy)
                        }
                    };
                    let _ = win.set_position(tauri::PhysicalPosition::new(
                        cx - (size.width as i32) / 2,
                        cy - (size.height as i32) / 2,
                    ));
                }
            }
            start_web_server(server, shared_for_server, app.handle().clone());

            let toggle_item = MenuItemBuilder::with_id("toggle", "Show / Hide Orb").build(app)?;
            let qr_item = MenuItemBuilder::with_id("qr", "Show QR Code").build(app)?;
            let folder_item =
                MenuItemBuilder::with_id("folder", "Open Received Folder").build(app)?;
            let regen_item = MenuItemBuilder::with_id("regen", "Regenerate Token").build(app)?;
            let mute_item = CheckMenuItemBuilder::with_id("mute", "Mute Sounds")
                .checked(initial_muted)
                .build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit").build(app)?;

            let tray_menu = MenuBuilder::new(app)
                .items(&[
                    &toggle_item,
                    &qr_item,
                    &folder_item,
                    &regen_item,
                    &mute_item,
                    &quit_item,
                ])
                .build()?;

            let mut tray = TrayIconBuilder::new()
                .menu(&tray_menu)
                .tooltip("Easy Drop")
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "toggle" => {
                        if let Some(win) = app.get_webview_window("main") {
                            if win.is_visible().unwrap_or(true) {
                                let _ = win.hide();
                            } else {
                                let _ = win.show();
                                let _ = win.set_focus();
                            }
                        }
                    }
                    "qr" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                        let _ = app.emit("tray-show-qr", ());
                    }
                    "folder" => {
                        let dir = shared_for_tray.lock().unwrap().received_dir.clone();
                        let _ = Command::new("explorer").arg(dir).spawn();
                    }
                    "regen" => {
                        let mut guard = shared_for_tray.lock().unwrap();
                        guard.token = generate_token();
                        guard.phone_connected_emitted = false;
                        guard.auth_failures.clear();
                        guard.save_current_config();
                        drop(guard);
                        let _ = app.emit("tray-show-qr", ());
                    }
                    "mute" => {
                        let mut guard = shared_for_tray.lock().unwrap();
                        guard.muted = !guard.muted;
                        let new_muted = guard.muted;
                        guard.save_current_config();
                        drop(guard);
                        let _ = app.emit("mute-changed", new_muted);
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                });

            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            Ok(())
        })
        .on_window_event(move |window, event| {
            if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                let mut added_any = false;
                let drops_dir = shared_for_drop.lock().unwrap().drops_dir.clone();
                for src_path in paths {
                    if src_path.is_file() {
                        let orig_name = src_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file");
                        if let Some((dest_name, dest_path, _)) =
                            create_unique_file(&drops_dir, orig_name)
                        {
                            if fs::copy(src_path, &dest_path).is_ok() {
                                let size = fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
                                shared_for_drop.lock().unwrap().add_file(dest_name, size);
                                added_any = true;
                            }
                        }
                    }
                }
                if added_any {
                    let _ = window.app_handle().emit("drop-sent", "file");
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_rejects_bad_inputs() {
        assert_eq!(sanitize_filename("..\\..\\evil.txt"), None);
        assert_eq!(sanitize_filename("../../evil.txt"), None);
        assert_eq!(sanitize_filename("a/b.txt"), None);
        assert_eq!(sanitize_filename("a\0b.txt"), None);
        assert_eq!(sanitize_filename("CON.txt"), None);
        assert_eq!(sanitize_filename("nul"), None);
        assert_eq!(sanitize_filename(""), None);
        assert_eq!(sanitize_filename("."), None);
        assert_eq!(sanitize_filename(".."), None);
        assert_eq!(sanitize_filename("... "), None);
    }

    #[test]
    fn sanitize_filename_normalizes_and_accepts_valid_inputs() {
        assert_eq!(sanitize_filename("a:b.txt"), Some("a_b.txt".into()));
        assert_eq!(sanitize_filename("x.exe."), Some("x.exe".into()));
        assert_eq!(sanitize_filename("x.exe "), Some("x.exe".into()));
        assert_eq!(sanitize_filename("photo.jpg"), Some("photo.jpg".into()));
        assert_eq!(
            sanitize_filename("Trip itinerary.pdf"),
            Some("Trip itinerary.pdf".into())
        );
    }

    #[test]
    fn inline_image_excludes_svg_and_html() {
        assert!(is_inline_image("photo.png"));
        assert!(is_inline_image("pic.JPG"));
        assert!(is_inline_image("shot.heic"));
        assert!(is_inline_image("anim.avif"));
        assert!(!is_inline_image("vector.svg"));
        assert!(!is_inline_image("page.html"));
        assert!(!is_inline_image("doc.pdf"));
    }

    #[test]
    fn content_types_are_extension_derived() {
        assert_eq!(content_type_for_extension("a.png"), "image/png");
        assert_eq!(content_type_for_extension("a.pdf"), "application/pdf");
        assert_eq!(
            content_type_for_extension("a.svg"),
            "application/octet-stream"
        );
        assert_eq!(
            content_type_for_extension("a.html"),
            "application/octet-stream"
        );
        assert_eq!(
            content_type_for_extension("a.unknown"),
            "application/octet-stream"
        );
    }
}
