//! File helpers for serving media on Windows.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

/// Open a file for reading without preventing it from being deleted.
///
/// Files opened the usual way cannot be deleted on Windows until they are
/// closed, so MyNVR could not clean up a recording while it is streamed.
pub fn open_shared(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
        .open(path)
}

/// Windows device names, which open a device in any directory
fn is_reserved(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if matches!(
        base.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) {
        return true;
    }

    let bytes = base.as_bytes();
    bytes.len() == 4
        && (base.starts_with("com") || base.starts_with("lpt"))
        && bytes[3].is_ascii_digit()
}

fn has_invalid_char(part: &str) -> bool {
    part.chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// An 8.3 short name, which is another name for a file with a long name
fn is_short_name(part: &str) -> bool {
    part.as_bytes()
        .windows(2)
        .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

/// Join a normalized URL path under root, or None if it is unsafe.
///
/// nginx resolves "." and ".." before a request reaches a location, so they
/// are rejected here. Names Windows would resolve differently than they read
/// are rejected too: device names, alternate data streams, short names and
/// names ending in a dot or a space.
pub fn safe_join(root: &str, relative_path: &str) -> Option<String> {
    let mut parts = vec![root.trim_end_matches('/').to_string()];

    for part in relative_path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }

        if part == ".." || has_invalid_char(part) || is_short_name(part) {
            return None;
        }

        if part.ends_with('.') || part.ends_with(' ') || is_reserved(part) {
            return None;
        }

        parts.push(part.to_string());
    }

    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_safe_paths() {
        assert_eq!(
            safe_join("C:/media/", "/recordings/2026-12-10/20/cam/52.21.mp4").as_deref(),
            Some("C:/media/recordings/2026-12-10/20/cam/52.21.mp4")
        );
        assert_eq!(safe_join("C:/web", "/").as_deref(), Some("C:/web"));
    }

    #[test]
    fn rejects_unsafe_paths() {
        for path in [
            "/../secret",
            "/clips/a:b",
            "/clips/x.mp4::$DATA",
            "/clips/PROGRA~1",
            "/clips/con",
            "/clips/NUL.txt",
            "/clips/com1",
            "/clips/name.",
            "/clips/name ",
            "/clips/a\\b",
        ] {
            assert_eq!(safe_join("C:/media", path), None, "{path}");
        }
        assert!(safe_join("C:/media", "/clips/console.log").is_some());
        assert!(safe_join("C:/media", "/clips/com10").is_some());
    }
}
