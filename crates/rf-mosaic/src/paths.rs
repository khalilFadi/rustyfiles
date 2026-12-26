//! Mosaic files-root paths. Relative keys use forward slashes and, on Windows,
//! lowercase so two casings of the same file hit one map entry.

use std::path::{Component, Path, PathBuf};

use rf_core::addrcmd::normalize_lexical;

/// Files root from `MOSAIC_FILES_ROOT`, else `configured` when non-empty, else
/// `Documents/Mosaic`.
pub fn files_root(configured: &Path) -> PathBuf {
    if let Some(from_env) = env_path("MOSAIC_FILES_ROOT") {
        return from_env;
    }
    if !configured.as_os_str().is_empty() {
        return configured.to_path_buf();
    }
    default_files_root()
}

pub fn default_files_root() -> PathBuf {
    if let Some(docs) = dirs::document_dir() {
        return docs.join("Mosaic");
    }
    dirs::home_dir()
        .map(|home| home.join("Documents").join("Mosaic"))
        .unwrap_or_else(|| PathBuf::from("Documents").join("Mosaic"))
}

pub fn env_path(name: &str) -> Option<PathBuf> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// Relative key for `abs` under `root`, or `None` when the path is outside the root.
pub fn relative_key(root: &Path, abs: &Path) -> Option<String> {
    relative_key_with(root, abs, cfg!(windows))
}

pub(crate) fn relative_key_with(root: &Path, abs: &Path, windows: bool) -> Option<String> {
    let root_n = normalize_lexical(root);
    let abs_n = normalize_lexical(abs);
    if !under_root_with(&root_n, &abs_n, windows) {
        return None;
    }
    let rel = strip_root(&root_n, &abs_n, windows)?;
    Some(map_key(&rel, windows))
}

fn under_root_with(root: &Path, abs: &Path, windows: bool) -> bool {
    strip_root(root, abs, windows).is_some()
}

pub(crate) fn map_key(rel: &str, windows: bool) -> String {
    let mut key = rel.replace('\\', "/");
    while key.starts_with('/') {
        key.remove(0);
    }
    while key.ends_with('/') && key.len() > 1 {
        key.pop();
    }
    if key == "." {
        key.clear();
    }
    if windows {
        key = key.to_lowercase();
    }
    key
}

fn strip_root(root: &Path, abs: &Path, windows: bool) -> Option<String> {
    let root_c: Vec<Component> = root.components().collect();
    let abs_c: Vec<Component> = abs.components().collect();
    if abs_c.len() < root_c.len() {
        return None;
    }
    for (a, b) in abs_c.iter().zip(root_c.iter()) {
        if !component_eq(a, b, windows) {
            return None;
        }
    }
    let rest: PathBuf = abs_c[root_c.len()..].iter().collect();
    // A leftover `..` means the lexical fold could not stay under the root.
    if rest.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    Some(rest.to_string_lossy().replace('\\', "/"))
}

fn component_eq(a: &Component, b: &Component, windows: bool) -> bool {
    if windows {
        a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    } else {
        a == b
    }
}

/// Best-effort SQLite file: env, then setting, then `{dir}/prisma/dev.db`, then
/// `MOSAIC_INSTALL/prisma/dev.db`. `None` means there is no database to open.
pub fn resolve_database_path(configured: &Path) -> Option<PathBuf> {
    if let Some(from_env) = env_path("MOSAIC_DATABASE_PATH") {
        return Some(as_db_file(from_env));
    }
    if !configured.as_os_str().is_empty() {
        if configured.is_file() {
            return Some(configured.to_path_buf());
        }
        if configured.is_dir() {
            let nested = configured.join("prisma").join("dev.db");
            if nested.is_file() {
                return Some(nested);
            }
        }
    }
    if let Some(install) = env_path("MOSAIC_INSTALL") {
        let nested = install.join("prisma").join("dev.db");
        if nested.is_file() {
            return Some(nested);
        }
    }
    None
}

fn as_db_file(path: PathBuf) -> PathBuf {
    if path.is_dir() {
        path.join("prisma").join("dev.db")
    } else {
        path
    }
}

/// SQLite URI that opens `path` read-only.
pub fn sqlite_ro_uri(path: &Path) -> String {
    let mut raw = path.to_string_lossy().replace('\\', "/");
    if !raw.starts_with('/') {
        // Windows drive path: file:///C:/...
        raw = format!("/{raw}");
    }
    let encoded = raw
        .split('/')
        .map(encode_uri_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("file:{encoded}?mode=ro")
}

fn encode_uri_segment(segment: &str) -> String {
    let mut out = String::new();
    for b in segment.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b':' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
