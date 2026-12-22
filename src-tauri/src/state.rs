use crate::utils::{generate_token, now_secs, pick_best_lan_ip, sanitize_filename};
use qrcode::render::svg;
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const BASE_PORT: u16 = 5055;
// No per-file size cap: uploads stream to disk, limited only by free space.
pub const MAX_TEXT_BYTES: usize = 100 * 1024; // 100 KB
pub const AUTH_MAX_FAILURES: u32 = 5;
pub const AUTH_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DropItem {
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
pub struct AppConfig {
    pub first_run_done: bool,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub orb_center_x: Option<i32>,
    #[serde(default)]
    pub orb_center_y: Option<i32>,
    #[serde(default)]
    pub pill_rect: Option<(i32, i32, i32, i32)>,
}

pub struct SharedState {
    pub items: Vec<DropItem>,
    pub received_items: Vec<DropItem>,
    pub next_id: u64,
    pub drops_dir: PathBuf,
    pub received_dir: PathBuf,
    pub config_path: PathBuf,
    pub token: String,
    pub bound_port: u16,
    pub auth_failures: HashMap<IpAddr, (u32, Instant)>,
    pub is_first_run: bool,
    pub phone_connected_emitted: bool,
    pub muted: bool,
    pub orb_center_x: Option<i32>,
    pub orb_center_y: Option<i32>,
    pub pill_rect: Option<(i32, i32, i32, i32)>,
}

impl SharedState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        drops_dir: PathBuf,
        received_dir: PathBuf,
        config_path: PathBuf,
        token: String,
        bound_port: u16,
        is_first_run: bool,
        muted: bool,
        orb_center_x: Option<i32>,
        orb_center_y: Option<i32>,
        pill_rect: Option<(i32, i32, i32, i32)>,
    ) -> Self {
        Self {
            items: Vec::new(),
            received_items: Vec::new(),
            next_id: 1,
            drops_dir,
            received_dir,
            config_path,
            token,
            bound_port,
            auth_failures: HashMap::new(),
            is_first_run,
            phone_connected_emitted: false,
            muted,
            orb_center_x,
            orb_center_y,
            pill_rect,
        }
    }

    pub fn save_current_config(&self) {
        let cfg = AppConfig {
            first_run_done: true,
            muted: self.muted,
            orb_center_x: self.orb_center_x,
            orb_center_y: self.orb_center_y,
            pill_rect: self.pill_rect,
        };
        let _ = save_config(&self.config_path, &cfg);
    }

    pub fn find_received_file(&self, id: u64) -> Option<(String, PathBuf)> {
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

    pub fn full_url(&self) -> String {
        let lan_ip = pick_best_lan_ip();
        format!(
            "http://{}:{}/?token={}",
            lan_ip, self.bound_port, self.token
        )
    }

    pub fn add_file(&mut self, filename: String, size: u64) {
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

    pub fn add_text(&mut self, content: String) {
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

    pub fn add_received_file(&mut self, filename: String, size: u64) {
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

    pub fn add_received_text(&mut self, content: String) {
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

    pub fn clear_all(&mut self) {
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

pub struct AppState(pub Arc<Mutex<SharedState>>);

pub fn lock_state<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Serialize)]
pub struct UploadProgress {
    pub filename: String,
    pub percent: u8,
}

#[derive(Serialize)]
pub struct ServerInfo {
    pub url: String,
    pub qr_svg: String,
}

pub fn load_or_create_config(config_path: &Path) -> (AppConfig, bool) {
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
        pill_rect: None,
    };
    let _ = save_config(config_path, &cfg);
    (cfg, true)
}

pub fn save_config(config_path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(cfg).unwrap_or_default();
    fs::write(config_path, json)
}

pub fn build_server_info(url: &str) -> ServerInfo {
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

pub fn regenerate_token_inner(state: &mut SharedState) -> ServerInfo {
    state.token = generate_token();
    state.phone_connected_emitted = false;
    state.auth_failures.clear();
    state.save_current_config();
    let url = state.full_url();
    build_server_info(&url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> SharedState {
        let base = std::env::temp_dir().join("easy_drop_state_test");
        SharedState::new(
            base.join("drops"),
            base.join("received"),
            base.join("config.json"),
            "0123456789abcdef0123456789abcdef".into(),
            5055,
            false,
            false,
            None,
            None,
            None,
        )
    }

    #[test]
    fn full_url_includes_port_and_token() {
        let s = test_state();
        let url = s.full_url();
        assert!(url.starts_with("http://"), "unexpected url: {url}");
        assert!(
            url.ends_with(":5055/?token=0123456789abcdef0123456789abcdef"),
            "unexpected url: {url}"
        );
    }

    #[test]
    fn received_items_truncate_to_ten() {
        let mut s = test_state();
        for i in 0..15 {
            s.add_received_text(format!("msg {}", i));
        }
        assert_eq!(s.received_items.len(), 10);
        match &s.received_items[0] {
            DropItem::Text { content, .. } => assert_eq!(content, "msg 14"),
            _ => panic!("expected text item"),
        }
    }

    #[test]
    fn regenerate_token_resets_connection_flag_and_length() {
        let mut s = test_state();
        let old = s.token.clone();
        s.phone_connected_emitted = true;
        let info = regenerate_token_inner(&mut s);
        assert_eq!(s.token.len(), 32);
        assert_ne!(s.token, old);
        assert!(!s.phone_connected_emitted);
        assert!(info.url.contains(&s.token));
    }
}
