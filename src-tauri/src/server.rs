use crate::state::{
    lock_state, SharedState, UploadProgress, AUTH_MAX_FAILURES, AUTH_WINDOW, BASE_PORT,
    MAX_TEXT_BYTES,
};
use crate::utils::{
    constant_time_eq, content_type_for_extension, create_unique_file, extract_query_param,
    is_inline_image, now_secs, sanitize_filename, truncate_utf8,
};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};


fn upload_success_body(filename: &str, size: u64) -> String {
    serde_json::json!({"ok": true, "filename": filename, "size": size}).to_string()
}

fn upload_error_body(message: &str) -> String {
    serde_json::json!({"ok": false, "error": message}).to_string()
}

fn upload_error_response(status: u16, message: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    Response::from_string(upload_error_body(message))
        .with_header(header)
        .with_status_code(StatusCode(status))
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
    let mut guard = lock_state(state);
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
    let mut guard = lock_state(state);
    let now = Instant::now();
    let entry = guard.auth_failures.entry(ip).or_insert((0, now));
    if now.duration_since(entry.1) >= AUTH_WINDOW {
        *entry = (1, now);
    } else {
        entry.0 = entry.0.saturating_add(1);
    }
}

fn clear_auth_failure(state: &Mutex<SharedState>, ip: IpAddr) {
    lock_state(state).auth_failures.remove(&ip);
}

pub fn bind_server() -> Option<(Server, u16)> {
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

pub fn start_web_server(server: Server, state: Arc<Mutex<SharedState>>, app: AppHandle) {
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
    let bound_port = lock_state(&state).bound_port;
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

    let expected_token = lock_state(&state).token.clone();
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
                let mut guard = lock_state(&state);
                if !guard.phone_connected_emitted {
                    guard.phone_connected_emitted = true;
                    let _ = app.emit("phone-connected", ());
                }
            }
            let html = build_mobile_html();
            let header = Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
            let _ = request.respond(Response::from_string(html).with_header(header));
        }
        (Method::Get, "/api/items") => {
            let json = {
                let guard = lock_state(&state);
                serde_json::to_string(&guard.items).unwrap_or_else(|_| "[]".to_string())
            };
            let header =
                Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
            let _ = request.respond(Response::from_string(json).with_header(header));
        }
        (Method::Post, "/api/clear") => {
            {
                let mut guard = lock_state(&state);
                guard.clear_all();
            }
            let header =
                Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
            let _ = request.respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
        }
        (Method::Post, "/api/upload-text") => {
            let mut body = String::new();
            let _ = request
                .as_reader()
                .take(MAX_TEXT_BYTES as u64)
                .read_to_string(&mut body);

            let mut text = if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
                val.get("text")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or(body)
            } else {
                body
            };

            truncate_utf8(&mut text, MAX_TEXT_BYTES);

            if !text.trim().is_empty() {
                if let Ok(mut clipboard) = arboard::Clipboard::new() {
                    let _ = clipboard.set_text(text.clone());
                }
                lock_state(&state).add_received_text(text);
                let _ = app.emit("drop-received", "text");
            }

            let header =
                Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
            let _ = request.respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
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

            let received_dir = lock_state(&state).received_dir.clone();
            let Some((dest_name, dest_path, reserved_file)) =
                create_unique_file(&received_dir, &raw_name)
            else {
                eprintln!("[upload] invalid filename rejected: {raw_name:?}");
                let _ = request.respond(upload_error_response(400, "Invalid filename"));
                return;
            };
            // Drop placeholder handle so we can atomically rename .part over it on Windows.
            drop(reserved_file);

            let mut part_os = dest_path.as_os_str().to_os_string();
            part_os.push(".part");
            let part_path = PathBuf::from(part_os);
            let part_file = match File::create(&part_path) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!(
                        "[upload] failed to create part file for {dest_name}: {e}"
                    );
                    let _ = fs::remove_file(&dest_path);
                    let _ = request.respond(upload_error_response(
                        500,
                        &format!("Could not create file on PC: {e}"),
                    ));
                    return;
                }
            };
            // No file-size cap: stream straight to disk (3 GB+ is fine);
            // the only real limit is free disk space, surfaced as a write error.
            let mut writer = BufWriter::with_capacity(1024 * 1024, part_file);

            let mut buf = [0u8; 262144];
            let mut total: u64 = 0;
            let mut failure: Option<(u16, String)> = None;
            let mut last_emit = Instant::now();
            let reader = request.as_reader();

            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Err(e) = writer.write_all(&buf[..n]) {
                            eprintln!(
                                "[upload] disk write failed for {dest_name} after {total} bytes: {e}"
                            );
                            failure = Some((
                                500,
                                format!("Could not write file on PC (disk full?): {e}"),
                            ));
                            break;
                        }
                        total += n as u64;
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
                    Err(e) => {
                        eprintln!(
                            "[upload] read/disconnect for {dest_name} after {total} bytes: {e}"
                        );
                        failure = Some((
                            400,
                            format!("Upload interrupted after {total} bytes: {e}"),
                        ));
                        break;
                    }
                }
            }

            if failure.is_none() {
                if let Some(expected_len) = content_length {
                    if total != expected_len {
                        eprintln!(
                            "[upload] length mismatch for {dest_name}: got {total}, expected {expected_len}"
                        );
                        failure = Some((
                            400,
                            format!(
                                "Incomplete upload: received {total} of {expected_len} bytes"
                            ),
                        ));
                    }
                }
            }

            // Flush + sync + close BEFORE rename and before the 200, so the
            // phone's confirmation means the bytes are really on disk.
            if failure.is_none() {
                if let Err(e) = writer.flush().and_then(|_| writer.get_ref().sync_all()) {
                    eprintln!("[upload] flush/sync failed for {dest_name} ({total} bytes): {e}");
                    failure = Some((500, format!("Could not finish file on PC: {e}")));
                }
            }
            drop(writer);

            if let Some((status, message)) = failure {
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&dest_path);
                let _ = request.respond(upload_error_response(status, &message));
                return;
            }

            // Rename with short retries: AV/indexer can transiently lock the
            // reserved placeholder on Windows.
            let mut rename_err: Option<std::io::Error> = None;
            for attempt in 0..6 {
                match fs::rename(&part_path, &dest_path) {
                    Ok(()) => {
                        rename_err = None;
                        break;
                    }
                    Err(e) => {
                        rename_err = Some(e);
                        if attempt < 5 {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            }
            if let Some(e) = rename_err {
                eprintln!(
                    "[upload] rename failed for {dest_name} ({total} bytes) after retries: {e}"
                );
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&dest_path);
                let _ = request.respond(upload_error_response(
                    500,
                    &format!("Could not save file on PC: {e}"),
                ));
                return;
            }

            lock_state(&state).add_received_file(dest_name.clone(), total);
            let _ = app.emit("upload-complete", dest_name.clone());
            let _ = app.emit("drop-received", "file");
            let header =
                Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
            let _ = request.respond(
                Response::from_string(upload_success_body(&dest_name, total)).with_header(header),
            );
        }
        (Method::Get, path) if path.starts_with("/file/") => {
            let encoded = &path["/file/".len()..];
            let decoded = urlencoding::decode(encoded)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| encoded.to_string());

            let Some(safe_name) = sanitize_filename(&decoded) else {
                let _ = request
                    .respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
                return;
            };

            let file_path = lock_state(&state).drops_dir.join(&safe_name);
            if file_path.is_file() {
                if let Ok(file) = File::open(&file_path) {
                    let want_inline = extract_query_param(&url, "inline").as_deref() == Some("1")
                        && is_inline_image(&safe_name);
                    let disp_kind = if want_inline { "inline" } else { "attachment" };
                    let disp = build_content_disposition(disp_kind, &safe_name);
                    let disp_header = Header::from_bytes("Content-Disposition", disp.as_bytes())
                        .or_else(|_| Header::from_bytes("Content-Disposition", b"attachment"))
                        .expect("static attachment header is valid");
                    let ctype = content_type_for_extension(&safe_name);
                    let mut resp = Response::from_file(file)
                        .with_header(Header::from_bytes("Content-Type", ctype).unwrap())
                        .with_header(disp_header)
                        .with_header(
                            Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap(),
                        );
                    if want_inline {
                        resp = resp.with_header(
                            Header::from_bytes("Content-Security-Policy", "sandbox").unwrap(),
                        );
                    }
                    let _ = request.respond(resp);
                    return;
                }
            }
            let _ = request
                .respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
        }
        _ => {
            let _ = request
                .respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
        }
    }
}
pub fn build_content_disposition(disp_kind: &str, filename: &str) -> String {
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && c != '"' && c != '\r' && c != '\n' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = urlencoding::encode(filename);
    format!(
        "{}; filename=\"{}\"; filename*=UTF-8''{}",
        disp_kind, ascii_fallback, encoded
    )
}

fn build_mobile_html() -> &'static str {
    r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no, viewport-fit=cover">
<title>Easydrop</title>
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
    <h1>Easydrop</h1>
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
    if (bytes < 1073741824) return (bytes / 1048576).toFixed(1) + " MB";
    return (bytes / 1073741824).toFixed(2) + " GB";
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

  function uploadSingleFile(file, onProgress, onFinishing) {
    return new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest();
      xhr.open("POST", "/api/upload-file?name=" + encodeURIComponent(file.name));
      xhr.setRequestHeader("X-PhoneDrop-Token", authToken);
      xhr.timeout = 0; // never time out large uploads
      xhr.upload.onprogress = (e) => {
        if (!e.lengthComputable) return;
        onProgress(e.loaded, e.total);
        // All bytes sent != saved. Wait for the PC's 200 confirmation.
        if (e.loaded >= e.total && onFinishing) onFinishing();
      };
      xhr.onload = () => {
        if (xhr.status >= 200 && xhr.status < 300) { resolve(); return; }
        let msg = "";
        try { msg = (JSON.parse(xhr.responseText) || {}).error || ""; } catch {}
        if (!msg) msg = (xhr.responseText || "").trim();
        reject({ status: xhr.status, message: msg || ("HTTP " + xhr.status) });
      };
      xhr.onerror = () => reject({ status: 0, message: "Connection to PC dropped during upload" });
      xhr.ontimeout = () => reject({ status: 0, message: "Upload timed out" });
      xhr.onabort = () => reject({ status: 0, message: "Upload cancelled" });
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
        }, () => {
          fill.style.width = "99%";
          label.textContent = "Finishing on PC…";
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
      if (err && err.status === 401) stopPolling();
      showBanner(err && err.status === 401
        ? "Session expired — please re-scan the QR code."
        : "Upload failed" + (err && err.status ? " (" + err.status + ")" : "") +
          ": " + ((err && err.message) || "unknown error"));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_json_bodies_escape_and_report() {
        let ok = upload_success_body("big \"video\".mp4", 3_221_225_472);
        let v: serde_json::Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["size"], 3_221_225_472u64);
        let err = upload_error_body("disk full");
        let v: serde_json::Value = serde_json::from_str(&err).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "disk full");
    }

    #[test]
    fn content_disposition_supports_tamil_filename() {
        let name = "வணக்கம்.pdf";
        let header_val = build_content_disposition("attachment", name);
        assert!(
            header_val.starts_with("attachment; filename=\"_______.pdf\"; filename*=UTF-8''"),
            "unexpected header: {header_val}"
        );
        let encoded_part = header_val.split("filename*=UTF-8''").nth(1).unwrap();
        assert_eq!(urlencoding::decode(encoded_part).unwrap(), name);
        assert!(Header::from_bytes("Content-Disposition", header_val.as_bytes()).is_ok());
    }
}
