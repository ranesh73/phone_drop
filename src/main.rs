#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use qrcode::{Color as QrColor, QrCode};
use serde::Serialize;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server, StatusCode};

const SERVER_PORT: u16 = 5055;
const BUBBLE_SIZE: egui::Vec2 = egui::vec2(96.0, 96.0);
const EXPANDED_SIZE: egui::Vec2 = egui::vec2(240.0, 290.0);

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

struct SharedState {
    items: Vec<DropItem>,
    next_id: u64,
    drops_dir: PathBuf,
    received_dir: PathBuf,
}

impl SharedState {
    fn new(drops_dir: PathBuf, received_dir: PathBuf) -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
            drops_dir,
            received_dir,
        }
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

type FlashState = Arc<Mutex<Option<(String, Instant)>>>;

fn set_flash(flash: &FlashState, msg: &str, secs: u64) {
    if let Ok(mut guard) = flash.lock() {
        *guard = Some((msg.to_string(), Instant::now() + Duration::from_secs(secs)));
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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

fn unique_dest_path(dir: &Path, original_name: &str) -> (String, PathBuf) {
    let sanitized = Path::new(original_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();

    let candidate = dir.join(&sanitized);
    if !candidate.exists() {
        return (sanitized, candidate);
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
        let name = format!("{}_{}{}", stem, i, ext);
        let path = dir.join(&name);
        if !path.exists() {
            return (name, path);
        }
    }
    (sanitized, candidate)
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

fn start_web_server(state: Arc<Mutex<SharedState>>, flash: FlashState) {
    thread::spawn(move || {
        let addr = format!("0.0.0.0:{}", SERVER_PORT);
        let server = match Server::http(&addr) {
            Ok(s) => s,
            Err(_) => return,
        };

        for mut request in server.incoming_requests() {
            let url = request.url().to_string();
            let path_only = url.split('?').next().unwrap_or(&url);
            let method = request.method().clone();

            match (method, path_only) {
                (Method::Get, "/") => {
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
                    let _ = request.as_reader().read_to_string(&mut body);

                    let text = if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
                        val.get("text")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or(body)
                    } else {
                        body
                    };

                    if !text.trim().is_empty() {
                        if let Ok(mut clipboard) = arboard::Clipboard::new() {
                            let _ = clipboard.set_text(text);
                        }
                        set_flash(&flash, "Got Text!", 2);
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

                    let raw_name = extract_query_param(&url, "name")
                        .or(header_name)
                        .unwrap_or_else(|| format!("upload_{}.bin", now_secs()));

                    let received_dir = {
                        let guard = state.lock().unwrap();
                        guard.received_dir.clone()
                    };
                    let (_, dest_path) = unique_dest_path(&received_dir, &raw_name);

                    let mut buf = Vec::new();
                    if request.as_reader().read_to_end(&mut buf).is_ok()
                        && fs::write(&dest_path, &buf).is_ok()
                    {
                        set_flash(&flash, "Got File!", 2);
                        let header =
                            Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                                .unwrap();
                        let _ = request
                            .respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
                    } else {
                        let _ = request.respond(
                            Response::from_string("Upload failed")
                                .with_status_code(StatusCode(500)),
                        );
                    }
                }
                (Method::Get, path) if path.starts_with("/file/") => {
                    let encoded = &path["/file/".len()..];
                    let decoded = urlencoding::decode(encoded)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| encoded.to_string());

                    let safe_name = Path::new(&decoded)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("");

                    let file_path = {
                        let guard = state.lock().unwrap();
                        guard.drops_dir.join(safe_name)
                    };

                    if !safe_name.is_empty() && file_path.is_file() {
                        if let Ok(mut file) = fs::File::open(&file_path) {
                            let mut buf = Vec::new();
                            if file.read_to_end(&mut buf).is_ok() {
                                let disp = format!(
                                    "attachment; filename=\"{}\"",
                                    safe_name.replace('"', "_")
                                );
                                let h1 = Header::from_bytes(
                                    "Content-Type",
                                    "application/octet-stream",
                                )
                                .unwrap();
                                let h2 =
                                    Header::from_bytes("Content-Disposition", disp.as_bytes())
                                        .unwrap();
                                let _ = request.respond(
                                    Response::from_data(buf).with_header(h1).with_header(h2),
                                );
                                continue;
                            }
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
    });
}

fn build_mobile_html() -> &'static str {
    r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Phone Drop</title>
<style>
  :root {
    --bg: #0f172a;
    --card: #1e293b;
    --border: #334155;
    --accent: #38bdf8;
    --text: #f8fafc;
    --muted: #94a3b8;
    --success: #22c55e;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: var(--bg);
    color: var(--text);
    padding: 16px;
    max-width: 600px;
    margin: 0 auto;
  }
  header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 16px;
    padding-bottom: 12px;
    border-bottom: 1px solid var(--border);
  }
  h1 { font-size: 1.25rem; color: var(--accent); }
  h2 { font-size: 0.95rem; color: var(--muted); margin-bottom: 8px; }
  .clear-btn {
    background: transparent;
    color: var(--muted);
    border: 1px solid var(--border);
    padding: 6px 12px;
    border-radius: 8px;
    font-size: 0.85rem;
    cursor: pointer;
  }
  .section { margin-bottom: 20px; }
  .list { display: flex; flex-direction: column; gap: 12px; }
  .card {
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 14px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .title { font-weight: 600; word-break: break-word; font-size: 0.95rem; }
  .meta { font-size: 0.78rem; color: var(--muted); }
  textarea {
    width: 100%;
    min-height: 72px;
    background: #0f172a;
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 10px;
    font-family: inherit;
    font-size: 0.95rem;
    resize: vertical;
  }
  .row { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  .file-label {
    display: inline-block;
    background: #0f172a;
    color: var(--accent);
    border: 1px dashed var(--accent);
    padding: 10px 14px;
    border-radius: 8px;
    font-size: 0.9rem;
    font-weight: 600;
    cursor: pointer;
    text-align: center;
    width: 100%;
  }
  input[type="file"] { display: none; }
  .status { font-size: 0.85rem; color: var(--success); min-height: 1.1em; }
  .text-body {
    background: #0f172a;
    padding: 10px;
    border-radius: 8px;
    font-size: 0.9rem;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 220px;
    overflow-y: auto;
  }
  .btn {
    display: inline-block;
    text-align: center;
    background: var(--accent);
    color: #0f172a;
    font-weight: 600;
    text-decoration: none;
    padding: 10px 14px;
    border-radius: 8px;
    border: none;
    font-size: 0.9rem;
    cursor: pointer;
  }
  .empty {
    text-align: center;
    color: var(--muted);
    margin-top: 24px;
    font-size: 0.95rem;
  }
</style>
</head>
<body>
  <header>
    <h1>Phone Drop</h1>
    <button class="clear-btn" onclick="clearAll()">Clear All</button>
  </header>

  <div class="section">
    <h2>Send to Laptop</h2>
    <div class="card">
      <textarea id="sendText" placeholder="Type or paste text/link to copy to laptop clipboard..."></textarea>
      <div class="row">
        <button class="btn" id="sendTextBtn" onclick="sendTextToLaptop()">Send Text</button>
        <span id="textStatus" class="status"></span>
      </div>
      <label class="file-label">
        Choose Photo, Video, or File
        <input type="file" id="fileInput" onchange="uploadFile(this)">
      </label>
      <div id="fileStatus" class="status"></div>
    </div>
  </div>

  <div class="section">
    <h2>Dropped from Laptop</h2>
    <div id="list" class="list">
      <div class="empty">Waiting for drops from your laptop...</div>
    </div>
  </div>

<script>
  let lastJson = "";
  function formatBytes(bytes) {
    if (bytes < 1024) return bytes + " B";
    if (bytes < 1048576) return (bytes / 1024).toFixed(1) + " KB";
    return (bytes / 1048576).toFixed(2) + " MB";
  }
  function escapeHtml(str) {
    return str.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }
  async function sendTextToLaptop() {
    const ta = document.getElementById("sendText");
    const status = document.getElementById("textStatus");
    const text = ta.value;
    if (!text.trim()) return;
    try {
      const res = await fetch("/api/upload-text", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ text })
      });
      if (res.ok) {
        ta.value = "";
        status.textContent = "Sent!";
        setTimeout(() => { status.textContent = ""; }, 1800);
      }
    } catch {
      status.textContent = "Failed";
    }
  }
  async function uploadFile(input) {
    const file = input.files[0];
    if (!file) return;
    const status = document.getElementById("fileStatus");
    status.textContent = "Uploading " + file.name + "...";
    try {
      const res = await fetch("/api/upload-file?name=" + encodeURIComponent(file.name), {
        method: "POST",
        body: file
      });
      if (res.ok) {
        status.textContent = "Sent " + file.name + "!";
        setTimeout(() => { status.textContent = ""; }, 2500);
      } else {
        status.textContent = "Upload failed";
      }
    } catch {
      status.textContent = "Upload error";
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
    const orig = btn.textContent;
    btn.textContent = "Copied!";
    btn.style.background = "var(--success)";
    setTimeout(() => {
      btn.textContent = orig;
      btn.style.background = "var(--accent)";
    }, 1200);
  }
  async function clearAll() {
    await fetch("/api/clear", { method: "POST" });
    fetchItems();
  }
  async function fetchItems() {
    try {
      const res = await fetch("/api/items");
      const text = await res.text();
      if (text === lastJson) return;
      lastJson = text;
      const items = JSON.parse(text);
      const list = document.getElementById("list");
      if (!items.length) {
        list.innerHTML = '<div class="empty">Waiting for drops from your laptop...</div>';
        return;
      }
      list.innerHTML = "";
      for (const item of items) {
        const card = document.createElement("div");
        card.className = "card";
        if (item.kind === "file") {
          const url = "/file/" + encodeURIComponent(item.filename);
          card.innerHTML = `
            <div class="title">${escapeHtml(item.filename)}</div>
            <div class="meta">${formatBytes(item.size)}</div>
            <a class="btn" href="${url}" download>Download</a>
          `;
        } else {
          const pre = document.createElement("div");
          pre.className = "text-body";
          pre.textContent = item.content;
          const btn = document.createElement("button");
          btn.className = "btn";
          btn.textContent = "Copy Text";
          btn.onclick = () => copyText(btn, item.content);
          card.appendChild(pre);
          card.appendChild(btn);
        }
        list.appendChild(card);
      }
    } catch (e) {}
  }
  fetchItems();
  setInterval(fetchItems, 1500);
</script>
</body>
</html>"#
}

struct PhoneDropApp {
    state: Arc<Mutex<SharedState>>,
    flash: FlashState,
    server_url: String,
    show_qr: bool,
    qr_matrix: Option<(usize, Vec<bool>)>,
}

impl PhoneDropApp {
    fn new(state: Arc<Mutex<SharedState>>, flash: FlashState, server_url: String) -> Self {
        let qr_matrix = QrCode::new(server_url.as_bytes()).ok().map(|code| {
            let width = code.width();
            let modules = code
                .to_colors()
                .into_iter()
                .map(|c| c == QrColor::Dark)
                .collect();
            (width, modules)
        });

        Self {
            state,
            flash,
            server_url,
            show_qr: false,
            qr_matrix,
        }
    }

    fn send_clipboard_text(&mut self) {
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            if let Ok(text) = clipboard.get_text() {
                if !text.trim().is_empty() {
                    let mut guard = self.state.lock().unwrap();
                    guard.add_text(text);
                    set_flash(&self.flash, "Sent!", 2);
                }
            }
        }
    }

    fn toggle_qr(&mut self, ctx: &egui::Context) {
        self.show_qr = !self.show_qr;
        let size = if self.show_qr {
            EXPANDED_SIZE
        } else {
            BUBBLE_SIZE
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
    }

    fn open_received_folder(&self) {
        let dir = {
            let guard = self.state.lock().unwrap();
            guard.received_dir.clone()
        };
        let _ = Command::new("explorer").arg(dir).spawn();
    }
}

impl eframe::App for PhoneDropApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let mut added_any = false;
            let drops_dir = {
                let guard = self.state.lock().unwrap();
                guard.drops_dir.clone()
            };

            for file in dropped {
                if let Some(src_path) = file.path {
                    if src_path.is_file() {
                        let orig_name = src_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file");
                        let (dest_name, dest_path) = unique_dest_path(&drops_dir, orig_name);
                        if fs::copy(&src_path, &dest_path).is_ok() {
                            let size = fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
                            let mut guard = self.state.lock().unwrap();
                            guard.add_file(dest_name, size);
                            added_any = true;
                        }
                    }
                }
            }
            if added_any {
                set_flash(&self.flash, "Sent!", 2);
            }
        }

        let active_flash = {
            let mut guard = self.flash.lock().unwrap();
            if let Some((msg, until)) = guard.as_ref() {
                if Instant::now() < *until {
                    Some(msg.clone())
                } else {
                    *guard = None;
                    None
                }
            } else {
                None
            }
        };

        // Poll periodically so background server flashes appear promptly
        ctx.request_repaint_after(Duration::from_millis(200));

        let bg_color = egui::Color32::from_rgb(0x0f, 0x17, 0x2a);
        let btn_color = egui::Color32::from_rgb(0x1e, 0x29, 0x3b);
        let border_color = match active_flash.as_deref() {
            Some("Got File!") | Some("Got Text!") => egui::Color32::from_rgb(0xa8, 0x55, 0xf7),
            Some(_) => egui::Color32::from_rgb(0x22, 0xc5, 0x5e),
            None => egui::Color32::from_rgb(0x38, 0xbd, 0xf8),
        };

        let frame = egui::Frame::none().fill(bg_color);
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            if !self.show_qr {
                let rect = ui.available_rect_before_wrap();
                let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());

                if response.drag_started_by(egui::PointerButton::Primary) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if response.double_clicked() {
                    self.toggle_qr(ctx);
                }

                let center = rect.center();
                let radius = (rect.width().min(rect.height()) * 0.5) - 6.0;
                let painter = ui.painter();
                painter.circle(
                    center,
                    radius,
                    btn_color,
                    egui::Stroke::new(2.5_f32, border_color),
                );

                let label = active_flash.as_deref().unwrap_or("Drop");
                painter.text(
                    center,
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(14.5),
                    egui::Color32::from_rgb(0xf8, 0xfa, 0xfc),
                );

                response.context_menu(|ui| {
                    if ui.button("Send Clipboard Text").clicked() {
                        self.send_clipboard_text();
                        ui.close_menu();
                    }
                    if ui.button("Open Received Folder").clicked() {
                        self.open_received_folder();
                        ui.close_menu();
                    }
                    if ui.button("Show/Hide QR Code").clicked() {
                        self.toggle_qr(ctx);
                        ui.close_menu();
                    }
                    if ui.button("Clear All Drops").clicked() {
                        self.state.lock().unwrap().clear_all();
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            } else {
                ui.vertical_centered(|ui| {
                    ui.add_space(8.0);
                    let header_resp = ui.add(
                        egui::Label::new(
                            egui::RichText::new("Scan to Connect")
                                .color(egui::Color32::from_rgb(0x38, 0xbd, 0xf8))
                                .strong(),
                        )
                        .sense(egui::Sense::click_and_drag()),
                    );
                    if header_resp.drag_started_by(egui::PointerButton::Primary) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if header_resp.double_clicked() {
                        self.toggle_qr(ctx);
                    }

                    ui.add_space(6.0);
                    if let Some((width, modules)) = &self.qr_matrix {
                        let qr_px = 180.0;
                        let (resp, painter) =
                            ui.allocate_painter(egui::vec2(qr_px, qr_px), egui::Sense::click());
                        painter.rect_filled(resp.rect, 6.0, egui::Color32::WHITE);
                        let pad = 8.0;
                        let cell = (qr_px - pad * 2.0) / (*width as f32);
                        for y in 0..*width {
                            for x in 0..*width {
                                if modules[y * *width + x] {
                                    let min = egui::pos2(
                                        resp.rect.min.x + pad + (x as f32) * cell,
                                        resp.rect.min.y + pad + (y as f32) * cell,
                                    );
                                    let r = egui::Rect::from_min_size(min, egui::vec2(cell, cell));
                                    painter.rect_filled(r, 0.0, egui::Color32::BLACK);
                                }
                            }
                        }
                        if resp.double_clicked() {
                            self.toggle_qr(ctx);
                        }
                    }

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(&self.server_url)
                            .size(11.5)
                            .color(egui::Color32::from_rgb(0x94, 0xa3, 0xb8)),
                    );
                    ui.add_space(6.0);
                    if ui.button("Collapse").clicked() {
                        self.toggle_qr(ctx);
                    }
                });
            }
        });
    }
}

fn main() -> eframe::Result<()> {
    let drops_dir = get_subdir("dropped_files");
    let received_dir = get_subdir("received_from_phone");
    let state = Arc::new(Mutex::new(SharedState::new(drops_dir, received_dir)));
    let flash: FlashState = Arc::new(Mutex::new(None));

    start_web_server(Arc::clone(&state), Arc::clone(&flash));

    let lan_ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let server_url = format!("http://{}:{}", lan_ip, SERVER_PORT);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(BUBBLE_SIZE)
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false),
        ..Default::default()
    };

    eframe::run_native(
        "phone_drop",
        options,
        Box::new(move |_cc| Ok(Box::new(PhoneDropApp::new(state, flash, server_url)))),
    )
}
