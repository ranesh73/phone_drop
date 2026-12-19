#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod server;
mod state;
mod utils;

use server::{bind_server, start_web_server};
use state::{load_or_create_config, regenerate_token_inner, AppState, SharedState};
use std::fs;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tauri::menu::{CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{DragDropEvent, Emitter, Manager, WindowEvent};
use utils::{create_unique_file, exe_dir, generate_token, get_subdir, pick_best_lan_ip};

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
        cfg.pill_rect,
    )));
    let shared_for_server = Arc::clone(&shared);
    let shared_for_drop = Arc::clone(&shared);
    let shared_for_tray = Arc::clone(&shared);

    tauri::Builder::default()
        .manage(AppState(shared))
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
            if let Some(win) = app.get_webview_window("main") {
                let scale = win.scale_factor().unwrap_or(1.0);
                let w = (84.0 * scale).round() as i32;
                let h = (84.0 * scale).round() as i32;
                if let Ok(Some(monitor)) = win.primary_monitor() {
                    let wa = monitor.work_area();
                    let wa_tuple = (
                        wa.position.x,
                        wa.position.y,
                        wa.size.width as i32,
                        wa.size.height as i32,
                    );
                    let margin = (12.0 * scale).round() as i32;
                    let mut guard = shared_for_server.lock().unwrap();
                    let raw_pos = match (guard.pill_rect, guard.orb_center_x, guard.orb_center_y) {
                        (Some((px, py, _, _)), _, _) => (px, py),
                        (None, Some(cx), Some(cy)) => (cx - w / 2, cy - h / 2),
                        _ => (
                            wa.position.x + wa.size.width as i32 - w - margin,
                            wa.position.y + (wa.size.height as i32 - h) / 2,
                        ),
                    };
                    let (final_x, final_y) =
                        commands::clamp_rect_to_work_area((raw_pos.0, raw_pos.1, w, h), wa_tuple, margin);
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
                        let dir = shared_for_tray.lock().unwrap().received_dir.clone();
                        let _ = Command::new("explorer").arg(dir).spawn();
                    }
                    "regen" => {
                        let mut guard = shared_for_tray.lock().unwrap();
                        let _ = regenerate_token_inner(&mut guard);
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
