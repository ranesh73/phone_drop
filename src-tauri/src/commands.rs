use crate::state::{
    build_server_info, lock_state, regenerate_token_inner, AppState, DropItem, ServerInfo,
    MAX_TEXT_BYTES,
};
use crate::utils::{is_openable_extension, sanitize_filename, truncate_utf8};
use std::fs;
use std::process::Command;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, State, WebviewWindow};
use url::Url;

#[cfg(target_os = "windows")]
#[link(name = "user32")]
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
    fn GetWindowLongPtrW(hwnd: isize, n_index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, n_index: i32, dw_new_long: isize) -> isize;
}

pub fn hide_from_alt_tab(window: &WebviewWindow) {
    let _ = window.set_skip_taskbar(true);

    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = window.hwnd() {
        const GWL_EXSTYLE: i32 = -20;
        const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
        const WS_EX_APPWINDOW: isize = 0x0004_0000;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_FRAMECHANGED: u32 = 0x0020;

        let hwnd_raw = hwnd.0 as isize;
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd_raw, GWL_EXSTYLE);
            let new_style = (ex_style | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW;
            SetWindowLongPtrW(hwnd_raw, GWL_EXSTYLE, new_style);
            SetWindowPos(
                hwnd_raw,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

#[tauri::command]
pub fn send_text(app: AppHandle, state: State<AppState>, text: String) -> bool {
    let mut trimmed = text;
    truncate_utf8(&mut trimmed, MAX_TEXT_BYTES);
    if !trimmed.trim().is_empty() {
        lock_state(&state.0).add_text(trimmed);
        let _ = app.emit("drop-sent", "text");
        return true;
    }
    false
}

#[tauri::command]
pub fn send_clipboard_text(app: AppHandle, state: State<AppState>) -> bool {
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        if let Ok(mut text) = clipboard.get_text() {
            truncate_utf8(&mut text, MAX_TEXT_BYTES);
            if !text.trim().is_empty() {
                lock_state(&state.0).add_text(text);
                let _ = app.emit("drop-sent", "text");
                return true;
            }
        }
    }
    false
}

#[tauri::command]
pub fn get_server_info(state: State<AppState>) -> ServerInfo {
    let url = lock_state(&state.0).full_url();
    build_server_info(&url)
}

#[tauri::command]
pub fn regenerate_token(state: State<AppState>) -> ServerInfo {
    let mut guard = lock_state(&state.0);
    regenerate_token_inner(&mut guard)
}

#[tauri::command]
pub fn take_first_run(state: State<AppState>) -> bool {
    let mut guard = lock_state(&state.0);
    let first = guard.is_first_run;
    guard.is_first_run = false;
    first
}

#[tauri::command]
pub fn open_received_folder(state: State<AppState>) {
    let dir = lock_state(&state.0).received_dir.clone();
    let _ = Command::new("explorer").arg(dir).spawn();
}

#[tauri::command]
pub fn clear_all_drops(state: State<AppState>) {
    lock_state(&state.0).clear_all();
}

pub fn clamp_rect_to_work_area(
    rect: (i32, i32, i32, i32),
    work_area: (i32, i32, i32, i32),
    margin: i32,
) -> (i32, i32) {
    let (x, y, w, h) = rect;
    let (wl, wt, ww, wh) = work_area;
    let min_x = wl + margin;
    let min_y = wt + margin;
    let max_x = (wl + ww - w - margin).max(min_x);
    let max_y = (wt + wh - h - margin).max(min_y);
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

pub fn compute_anchored_rect(
    pill: (i32, i32, i32, i32),
    new_w: i32,
    new_h: i32,
    work_area: (i32, i32, i32, i32),
    margin: i32,
) -> (i32, i32, &'static str) {
    let (px, py, pw, ph) = pill;
    let (wl, wt, ww, wh) = work_area;
    let pill_cx = px + pw / 2;
    let pill_cy = py + ph / 2;
    let mid_x = wl + ww / 2;
    let mid_y = wt + wh / 2;

    let (raw_x, horiz) = if pill_cx >= mid_x {
        (px + pw - new_w, "right")
    } else {
        (px, "left")
    };
    let (raw_y, vert) = if pill_cy >= mid_y {
        (py + ph - new_h, "bottom")
    } else {
        (py, "top")
    };

    let (clamped_x, clamped_y) =
        clamp_rect_to_work_area((raw_x, raw_y, new_w, new_h), work_area, margin);
    let anchor = match (vert, horiz) {
        ("top", "left") => "top-left",
        ("top", "right") => "top-right",
        ("bottom", "left") => "bottom-left",
        _ => "bottom-right",
    };
    (clamped_x, clamped_y, anchor)
}

pub fn apply_window_rect(win: &WebviewWindow, x: i32, y: i32, w: i32, h: i32) {
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = win.hwnd() {
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        unsafe {
            SetWindowPos(
                hwnd.0 as isize,
                0,
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return;
    }

    let scale = win.scale_factor().unwrap_or(1.0);
    let _ = win.set_size(LogicalSize::new(w as f64 / scale, h as f64 / scale));
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
}

#[tauri::command]
pub fn set_window_size(app: AppHandle, state: State<AppState>, width: f64, height: f64) -> String {
    let Some(win) = app.get_webview_window("main") else {
        return "center".to_string();
    };
    let scale = win.scale_factor().unwrap_or(1.0);
    let new_w = (width * scale).round() as i32;
    let new_h = (height * scale).round() as i32;
    let is_orb_target = width <= 90.0 && height <= 90.0;
    let margin = (12.0 * scale).round() as i32;

    let work_area = win
        .current_monitor()
        .or_else(|_| win.primary_monitor())
        .ok()
        .flatten()
        .map(|m| {
            let wa = m.work_area();
            (
                wa.position.x,
                wa.position.y,
                wa.size.width as i32,
                wa.size.height as i32,
            )
        });

    let pill_rect = {
        let mut guard = lock_state(&state.0);
        let current_rect = win
            .outer_position()
            .ok()
            .zip(win.outer_size().ok())
            .map(|(p, s)| (p.x, p.y, s.width as i32, s.height as i32));

        // Update the saved pill_rect ONLY when the window is currently collapsed at pill size
        if !is_orb_target {
            if let Some(rect) = current_rect {
                let old_logical_w = rect.2 as f64 / scale;
                if old_logical_w <= 90.0 {
                    guard.pill_rect = Some(rect);
                    guard.orb_center_x = Some(rect.0 + rect.2 / 2);
                    guard.orb_center_y = Some(rect.1 + rect.3 / 2);
                }
            }
        }

        guard
            .pill_rect
            .or(current_rect)
            .unwrap_or((0, 0, new_w, new_h))
    };

    if is_orb_target {
        let (rx, ry, rw, rh) = (pill_rect.0, pill_rect.1, new_w, new_h);
        let (new_x, new_y) = if let Some(wa) = work_area {
            clamp_rect_to_work_area((rx, ry, rw, rh), wa, margin)
        } else {
            (rx, ry)
        };
        apply_window_rect(&win, new_x, new_y, rw, rh);
        return "center".to_string();
    }

    let (new_x, new_y, anchor) = if let Some(wa) = work_area {
        compute_anchored_rect(pill_rect, new_w, new_h, wa, margin)
    } else {
        (pill_rect.0, pill_rect.1, "top-left")
    };
    apply_window_rect(&win, new_x, new_y, new_w, new_h);
    anchor.to_string()
}

#[tauri::command]
pub fn get_received_items(state: State<AppState>) -> Vec<DropItem> {
    lock_state(&state.0).received_items.clone()
}

#[tauri::command]
pub fn open_received_file(state: State<AppState>, id: u64) {
    let found = lock_state(&state.0).find_received_file(id);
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
pub fn reveal_received_file(state: State<AppState>, id: u64) {
    let found = lock_state(&state.0).find_received_file(id);
    let Some((_safe_name, canon_path)) = found else {
        return;
    };
    let _ = opener::reveal(&canon_path);
}

#[tauri::command]
pub fn copy_text_to_clipboard(text: String) {
    let mut capped = text;
    truncate_utf8(&mut capped, MAX_TEXT_BYTES);
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let _ = clipboard.set_text(capped);
    }
}

#[tauri::command]
pub fn open_url(url: String) {
    let Ok(parsed) = Url::parse(url.trim()) else {
        return;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return;
    }
    let _ = opener::open_browser(parsed.as_str());
}

#[tauri::command]
pub fn remove_received_item(state: State<AppState>, id: u64) {
    lock_state(&state.0)
        .received_items
        .retain(|item| match item {
            DropItem::File { id: item_id, .. } | DropItem::Text { id: item_id, .. } => {
                *item_id != id
            }
        });
}

#[tauri::command]
pub fn copy_received_file_path(state: State<AppState>, id: u64) {
    let found = lock_state(&state.0).find_received_file(id);
    let Some((_safe_name, canon_path)) = found else {
        return;
    };
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let _ = clipboard.set_text(canon_path.to_string_lossy().to_string());
    }
}

#[tauri::command]
pub fn get_received_thumbnail(state: State<AppState>, filename: String) -> Option<String> {
    let safe_name = sanitize_filename(&filename)?;
    let path = lock_state(&state.0).received_dir.join(&safe_name);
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
    let mut b64 = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 {
            chunk[1] as usize
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            chunk[2] as usize
        } else {
            0
        };
        b64.push(TABLE[b0 >> 2] as char);
        b64.push(TABLE[((b0 & 3) << 4) | (b1 >> 4)] as char);
        b64.push(if chunk.len() > 1 {
            TABLE[((b1 & 15) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        b64.push(if chunk.len() > 2 {
            TABLE[b2 & 63] as char
        } else {
            '='
        });
    }
    Some(format!("data:{};base64,{}", mime, b64))
}

#[tauri::command]
pub fn snap_to_edge(app: AppHandle, state: State<AppState>) {
    if let Some(win) = app.get_webview_window("main") {
        let scale = win.scale_factor().unwrap_or(1.0);
        if let (Ok(Some(monitor)), Ok(pos), Ok(size)) = (
            win.current_monitor().or_else(|_| win.primary_monitor()),
            win.outer_position(),
            win.outer_size(),
        ) {
            let wa = monitor.work_area();
            let wa_tuple = (
                wa.position.x,
                wa.position.y,
                wa.size.width as i32,
                wa.size.height as i32,
            );
            let threshold = (28.0 * scale).round() as i32;
            let margin = (12.0 * scale).round() as i32;
            let w = size.width as i32;
            let h = size.height as i32;

            let left_edge = wa.position.x;
            let right_edge = wa.position.x + wa.size.width as i32;
            let win_right = pos.x + w;

            let mut target_x = pos.x;
            if (pos.x - left_edge).abs() <= threshold {
                target_x = left_edge + margin;
            } else if (right_edge - win_right).abs() <= threshold {
                target_x = right_edge - w - margin;
            }
            let (new_x, new_y) = clamp_rect_to_work_area((target_x, pos.y, w, h), wa_tuple, margin);
            if new_x != pos.x || new_y != pos.y {
                apply_window_rect(&win, new_x, new_y, w, h);
            }
            // Only record pill_rect when currently collapsed at pill size
            if (w as f64 / scale) <= 90.0 {
                let mut guard = lock_state(&state.0);
                guard.pill_rect = Some((new_x, new_y, w, h));
                guard.orb_center_x = Some(new_x + w / 2);
                guard.orb_center_y = Some(new_y + h / 2);
                guard.save_current_config();
            }
        }
    }
}

#[tauri::command]
pub fn is_muted(state: State<AppState>) -> bool {
    lock_state(&state.0).muted
}

#[tauri::command]
pub fn set_muted(app: AppHandle, state: State<AppState>, muted: bool) {
    let mut guard = lock_state(&state.0);
    guard.muted = muted;
    guard.save_current_config();
    drop(guard);
    let _ = app.emit("mute-changed", muted);
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchored_rect_expands_left_and_up_from_bottom_right() {
        let wa = (0, 0, 1920, 1032);
        let pill = (1824, 936, 84, 84);
        let (x, y, anchor) = compute_anchored_rect(pill, 340, 456, wa, 12);
        assert_eq!(anchor, "bottom-right");
        assert_eq!(x + 340, pill.0 + pill.2); // right edge pinned
        assert_eq!(y + 456, pill.1 + pill.3); // bottom edge pinned
    }

    #[test]
    fn anchored_rect_expands_right_and_down_from_top_left() {
        let wa = (0, 0, 1920, 1032);
        let pill = (12, 12, 84, 84);
        let (x, y, anchor) = compute_anchored_rect(pill, 340, 456, wa, 12);
        assert_eq!(anchor, "top-left");
        assert_eq!(x, 12);
        assert_eq!(y, 12);
    }

    #[test]
    fn clamp_keeps_offscreen_rect_inside_work_area() {
        let wa = (0, 0, 1920, 1032);
        let (x, y) = clamp_rect_to_work_area((5000, -200, 84, 84), wa, 12);
        assert_eq!(x, 1920 - 84 - 12);
        assert_eq!(y, 12);
    }
}
