#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod server;
mod state;
mod utils;

use server::{bind_server, start_web_server};
use state::{load_or_create_config, lock_state, regenerate_token_inner, AppState, SharedState};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tauri::menu::{CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{DragDropEvent, Emitter, Manager, Monitor, WindowEvent};
use utils::{create_unique_file, generate_token, now_secs};

fn fallback_temp_dir(sub: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("easydrop").join(sub);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn ensure_dir_or_temp(candidate: Option<PathBuf>, temp_sub: &str) -> PathBuf {
    if let Some(dir) = candidate {
        if fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    fallback_temp_dir(temp_sub)
}

fn log_error_to_file(log_dir: &Path, message: &str) {
    let _ = fs::create_dir_all(log_dir);
    let log_path = log_dir.join("easydrop.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(file, "[{}] {}", now_secs(), message);
    }
}

fn default_log_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("com.easydrop.app"))
        .unwrap_or_else(|| std::env::temp_dir().join("easydrop"))
}

fn monitor_contains_point(monitor: &Monitor, px: i32, py: i32) -> bool {
    let wa = monitor.work_area();
    px >= wa.position.x
        && py >= wa.position.y
        && px < wa.position.x + wa.size.width as i32
        && py < wa.position.y + wa.size.height as i32
}

fn pick_startup_monitor(
    win: &tauri::WebviewWindow,
    saved_center: Option<(i32, i32)>,
) -> Option<Monitor> {
    if let Some((cx, cy)) = saved_center {
        if let Ok(monitors) = win.available_monitors() {
            if let Some(m) = monitors
                .into_iter()
                .find(|m| monitor_contains_point(m, cx, cy))
            {
                return Some(m);
            }
        }
    }
    win.primary_monitor().ok().flatten()
}

fn main() {
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                commands::hide_from_alt_tab(&win);
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .invoke_handler(tauri::generate_handler![
            commands::send_text,
            commands::send_clipboard_text,
            commands::get_server_info,
            commands::regenerate_token,
            commands::take_first_run,
            commands::open_received_folder,
            commands::clear_all_drops,
            commands::set_window_size,
            commands::get_received_items,
            commands::open_received_file,
            commands::reveal_received_file,
            commands::copy_text_to_clipboard,
            commands::open_url,
            commands::remove_received_item,
            commands::copy_received_file_path,
            commands::get_received_thumbnail,
            commands::snap_to_edge,
            commands::is_muted,
            commands::set_muted,
            commands::quit_app
        ])
        .setup(move |app| {
            let paths = app.path();
            let config_dir = ensure_dir_or_temp(paths.app_config_dir().ok(), "config");
            let config_path = config_dir.join("easydrop_config.json");
            let local_data_dir = ensure_dir_or_temp(paths.app_local_data_dir().ok(), "data");
            let drops_dir = ensure_dir_or_temp(Some(local_data_dir.join("dropped_files")), "drops");
            let received_dir = {
                let downloads = paths.download_dir().ok().map(|d| d.join("Easydrop"));
                if let Some(dl_dir) = downloads {
                    if fs::create_dir_all(&dl_dir).is_ok() {
                        dl_dir
                    } else {
                        ensure_dir_or_temp(Some(local_data_dir.join("received")), "received")
                    }
                } else {
                    ensure_dir_or_temp(Some(local_data_dir.join("received")), "received")
                }
            };

            // Clean up leftover .part files and zero-byte placeholders from prior interrupted runs.
            if let Ok(entries) = fs::read_dir(&received_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file()
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.ends_with(".part"))
                    {
                        let _ = fs::remove_file(path);
                    }
                }
            }
            if let Ok(entries) = fs::read_dir(&drops_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && fs::metadata(&path).is_ok_and(|m| m.len() == 0) {
                        let _ = fs::remove_file(path);
                    }
                }
            }

            let (cfg, is_first_run) = load_or_create_config(&config_path);

            let Some((server, bound_port)) = bind_server() else {
                log_error_to_file(&local_data_dir, "Failed to bind local HTTP server");
                app.handle().exit(1);
                return Ok(());
            };

            // Always regenerate a fresh 128-bit CSPRNG pairing token on every app start
            let startup_token = generate_token();
            let initial_muted = cfg.muted;
            let shared = Arc::new(Mutex::new(SharedState::new(
                drops_dir,
                received_dir,
                config_path,
                startup_token,
                bound_port,
                is_first_run,
                initial_muted,
                cfg.orb_center_x,
                cfg.orb_center_y,
                cfg.pill_rect,
            )));
            let shared_for_server = Arc::clone(&shared);
            let shared_for_tray = Arc::clone(&shared);
            app.manage(AppState(shared));

            if let Some(win) = app.get_webview_window("main") {
                let scale = win.scale_factor().unwrap_or(1.0);
                let w = (84.0 * scale).round() as i32;
                let h = (84.0 * scale).round() as i32;
                let saved_center = {
                    let guard = lock_state(&shared_for_server);
                    match (guard.pill_rect, guard.orb_center_x, guard.orb_center_y) {
                        (Some((px, py, pw, ph)), _, _) => Some((px + pw / 2, py + ph / 2)),
                        (None, Some(cx), Some(cy)) => Some((cx, cy)),
                        _ => None,
                    }
                };
                if let Some(monitor) = pick_startup_monitor(&win, saved_center) {
                    let wa = monitor.work_area();
                    let wa_tuple = (
                        wa.position.x,
                        wa.position.y,
                        wa.size.width as i32,
                        wa.size.height as i32,
                    );
                    let margin = (12.0 * scale).round() as i32;
                    let mut guard = lock_state(&shared_for_server);
                    let raw_pos = match (guard.pill_rect, guard.orb_center_x, guard.orb_center_y) {
                        (Some((px, py, _, _)), _, _) => (px, py),
                        (None, Some(cx), Some(cy)) => (cx - w / 2, cy - h / 2),
                        _ => (
                            wa.position.x + wa.size.width as i32 - w - margin,
                            wa.position.y + (wa.size.height as i32 - h) / 2,
                        ),
                    };
                    let (final_x, final_y) = commands::clamp_rect_to_work_area(
                        (raw_pos.0, raw_pos.1, w, h),
                        wa_tuple,
                        margin,
                    );
                    guard.pill_rect = Some((final_x, final_y, w, h));
                    guard.orb_center_x = Some(final_x + w / 2);
                    guard.orb_center_y = Some(final_y + h / 2);
                    guard.save_current_config();
                    commands::apply_window_rect(&win, final_x, final_y, w, h);
                }
                commands::hide_from_alt_tab(&win);
                // Toggle hide/show once if already visible so Windows immediately drops it from Alt+Tab
                if win.is_visible().unwrap_or(false) {
                    let _ = win.hide();
                    let _ = win.show();
                    commands::hide_from_alt_tab(&win);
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
                .show_menu_on_left_click(false)
                .tooltip("Easydrop")
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(win) = app.get_webview_window("main") {
                            if win.is_visible().unwrap_or(true) {
                                let _ = win.hide();
                            } else {
                                commands::hide_from_alt_tab(&win);
                                let _ = win.show();
                                let _ = win.set_focus();
                            }
                        }
                    }
                })
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "toggle" => {
                        if let Some(win) = app.get_webview_window("main") {
                            if win.is_visible().unwrap_or(true) {
                                let _ = win.hide();
                            } else {
                                commands::hide_from_alt_tab(&win);
                                let _ = win.show();
                                let _ = win.set_focus();
                            }
                        }
                    }
                    "qr" => {
                        if let Some(win) = app.get_webview_window("main") {
                            commands::hide_from_alt_tab(&win);
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                        let _ = app.emit("tray-show-qr", ());
                    }
                    "folder" => {
                        let dir = lock_state(&shared_for_tray).received_dir.clone();
                        let _ = Command::new("explorer").arg(dir).spawn();
                    }
                    "regen" => {
                        let mut guard = lock_state(&shared_for_tray);
                        let _ = regenerate_token_inner(&mut guard);
                        drop(guard);
                        let _ = app.emit("tray-show-qr", ());
                    }
                    "mute" => {
                        let mut guard = lock_state(&shared_for_tray);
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
        .on_window_event(|window, event| {
            if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                let app_handle = window.app_handle().clone();
                let shared = Arc::clone(&window.state::<AppState>().0);
                let paths = paths.clone();
                std::thread::spawn(move || {
                    let mut added_any = false;
                    let drops_dir = lock_state(&shared).drops_dir.clone();
                    for src_path in paths {
                        if src_path.is_file() {
                            let orig_name = src_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("file");
                            if let Some((dest_name, dest_path, dest_file)) =
                                create_unique_file(&drops_dir, orig_name)
                            {
                                drop(dest_file);
                                if fs::copy(&src_path, &dest_path).is_ok() {
                                    let size =
                                        fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
                                    lock_state(&shared).add_file(dest_name, size);
                                    added_any = true;
                                } else {
                                    let _ = fs::remove_file(&dest_path);
                                }
                            }
                        }
                    }
                    if added_any {
                        let _ = app_handle.emit("drop-sent", "file");
                    }
                });
            }
        })
        .run(tauri::generate_context!());

    if let Err(err) = result {
        log_error_to_file(&default_log_dir(), &format!("Application error: {err}"));
        std::process::exit(1);
    }
}
