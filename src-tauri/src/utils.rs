use std::fs::{File, OpenOptions};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const OPENABLE_EXTENSIONS: &[&str] = &[
    // Images (svg intentionally excluded)
    "png", "jpg", "jpeg", "webp", "gif", "heic", "bmp", "avif",
    // Documents & text (html, htm, macro-enabled Office, and zip intentionally excluded)
    "pdf", "txt", "csv", "md", "json", // Audio & video
    "mp3", "mp4", "mov", "wav", // Non-macro Office Open XML
    "docx", "xlsx", "pptx",
];

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn generate_token() -> String {
    let mut bytes = [0u8; 16]; // 128 bits from OS CSPRNG
    getrandom::getrandom(&mut bytes).expect("OS CSPRNG failed while generating pairing token");
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn is_openable_extension(filename: &str) -> bool {
    if filename.contains(':') {
        return false;
    }
    let trimmed = filename.trim_end_matches(['.', ' ']);
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(ext.as_deref(), Some(e) if OPENABLE_EXTENSIONS.contains(&e))
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn truncate_utf8(s: &mut String, max: usize) {
    if s.len() <= max {
        return;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

pub fn is_reserved_windows_name(name: &str) -> bool {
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

pub fn sanitize_filename(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('/') || raw.contains('\\') {
        return None;
    }
    let cleaned = raw.replace(':', "_");
    let trimmed = cleaned.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || is_reserved_windows_name(trimmed)
    {
        return None;
    }
    let base = Path::new(trimmed).file_name()?.to_str()?;
    if base != trimmed {
        return None;
    }
    Some(trimmed.to_string())
}

pub fn content_type_for_extension(filename: &str) -> &'static str {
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

pub fn is_inline_image(filename: &str) -> bool {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    matches!(
        ext.as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "heic" | "bmp" | "avif")
    )
}

pub fn create_unique_file(dir: &Path, original_name: &str) -> Option<(String, PathBuf, File)> {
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

pub fn extract_query_param(url: &str, key: &str) -> Option<String> {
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

pub fn pick_best_lan_ip() -> String {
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
                    || lower.contains("local area connection*")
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

    #[test]
    fn openable_extension_allowlist_works() {
        assert!(is_openable_extension("photo.png"));
        assert!(is_openable_extension("notes.PDF"));
        assert!(is_openable_extension("report.docx"));
        assert!(!is_openable_extension("app.exe"));
        assert!(!is_openable_extension("macro.docm"));
        assert!(!is_openable_extension("archive.zip"));
        assert!(!is_openable_extension("vector.svg"));
        assert!(!is_openable_extension("page.html"));
        assert!(!is_openable_extension("stream:data.txt"));
    }

    #[test]
    fn extract_query_param_decodes_values() {
        assert_eq!(
            extract_query_param("/api/upload-file?name=hello%20world.txt&inline=1", "name"),
            Some("hello world.txt".into())
        );
        assert_eq!(extract_query_param("/?token=abc", "missing"), None);
    }

    #[test]
    fn constant_time_eq_compares_correctly() {
        assert!(constant_time_eq(b"secret123", b"secret123"));
        assert!(!constant_time_eq(b"secret123", b"secret124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        // Tamil characters are 3 bytes each in UTF-8; emoji is 4 bytes.
        let mut tamil = "வணக்கம்".to_string(); // 7 chars = 21 bytes
        truncate_utf8(&mut tamil, 5); // lands mid-char inside 2nd codepoint
        assert_eq!(tamil, "வ");
        assert!(tamil.len() <= 5);

        let mut emoji = "ab😀cd".to_string(); // 2 + 4 + 2 = 8 bytes
        truncate_utf8(&mut emoji, 4); // lands inside 4-byte emoji
        assert_eq!(emoji, "ab");
        assert!(emoji.len() <= 4);

        let mut exact = "வண".to_string(); // 6 bytes
        truncate_utf8(&mut exact, 6);
        assert_eq!(exact, "வண");
    }
}
