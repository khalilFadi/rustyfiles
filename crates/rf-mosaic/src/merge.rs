//! Match a folder to a Mosaic project or class, merge a hub tree with a disk
//! listing, and build the path→group map used when a hub token is configured.
//!
//! Overlay listing is for the owner folder itself in this version; a subfolder
//! still resolves to the same owner so a later caller can decide. This module
//! does not open SQLite. When a hub token is set, [`crate::cache`] looks up
//! group names in [`HubGroupMap`] and does not open `dev.db`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rf_core::{attrs, Entry, EntryKind};

use crate::hub::{HubOwner, HubTree, HubTreeItem, OwnerType};
use crate::paths::map_key;

/// Project or class that owns a folder under the Mosaic files root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedOwner {
    pub owner_type: OwnerType,
    pub owner_id: String,
    pub owner_folder: PathBuf,
}

/// Hub fields the listing keeps beside a merged [`Entry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubRowMeta {
    pub open_url: Option<String>,
    pub hub_id: String,
    pub source: String,
    pub is_drive_shortcut: bool,
    /// Drive MIME type from the hub tree (`mimeType`), for list icons on diskless shortcuts.
    pub mime_type: Option<String>,
}

/// File extension to ask Windows or the icon pack for a Drive-only hub row.
/// Google Drive for desktop registers `.gdoc`, `.gsheet`, and `.gslides`; the open URL
/// is a fallback when Mosaic sends no `mimeType`.
pub fn drive_list_icon_ext(mime_type: Option<&str>, open_url: Option<&str>) -> Option<&'static str> {
    if let Some(mime) = mime_type.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(ext) = ext_from_mime(mime) {
            return Some(ext);
        }
    }
    open_url.and_then(|url| ext_from_open_url(url.trim()))
}

fn ext_from_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    match base.as_str() {
        "application/vnd.google-apps.document" => Some("gdoc"),
        "application/vnd.google-apps.spreadsheet" => Some("gsheet"),
        "application/vnd.google-apps.presentation" => Some("gslides"),
        "application/vnd.google-apps.form" => Some("gform"),
        "application/vnd.google-apps.drawing" => Some("gdraw"),
        "application/vnd.google-apps.map" => Some("gmap"),
        "application/vnd.google-apps.site" => Some("gsite"),
        "application/vnd.google-apps.script" => Some("json"),
        "application/pdf" => Some("pdf"),
        "text/plain" => Some("txt"),
        "text/markdown" => Some("md"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "application/msword" => Some("doc"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.ms-powerpoint" => Some("ppt"),
        _ => None,
    }
}

fn ext_from_open_url(url: &str) -> Option<&'static str> {
    if url.is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("docs.google.com/document/") {
        Some("gdoc")
    } else if lower.contains("docs.google.com/spreadsheets/") {
        Some("gsheet")
    } else if lower.contains("docs.google.com/presentation/") {
        Some("gslides")
    } else if lower.contains("docs.google.com/forms/") {
        Some("gform")
    } else if lower.contains("docs.google.com/drawings/") {
        Some("gdraw")
    } else if lower.contains("docs.google.com/sites/") {
        Some("gsite")
    } else {
        None
    }
}

/// One header or item after a hub tree is merged with a disk listing.
#[derive(Clone, Debug)]
pub enum MergedRow {
    Header(String),
    Item { entry: Entry, meta: Option<HubRowMeta> },
}

/// Grouped rows in hub order, then disk files the tree did not mention.
#[derive(Clone, Debug, Default)]
pub struct MergedListing {
    pub rows: Vec<MergedRow>,
}

impl MergedListing {
    /// Entries in listing order, without the group headers.
    pub fn entries(&self) -> Vec<Entry> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                MergedRow::Item { entry, .. } => Some(entry.clone()),
                MergedRow::Header(_) => None,
            })
            .collect()
    }

    /// Hub metadata aligned with [`Self::entries`]. Disk-only extras are `None`.
    pub fn meta(&self) -> Vec<Option<HubRowMeta>> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                MergedRow::Item { meta, .. } => Some(meta.clone()),
                MergedRow::Header(_) => None,
            })
            .collect()
    }
}

/// Relative-path key → named group, built from one or more hub trees.
#[derive(Clone, Debug, Default)]
pub struct HubGroupMap {
    inner: HashMap<String, String>,
    windows: bool,
}

impl HubGroupMap {
    pub fn new() -> Self {
        Self { inner: HashMap::new(), windows: cfg!(windows) }
    }

    /// Replace every key that belongs to this tree's owner folder, then insert
    /// the tree's items. Other owners already in the map stay.
    pub fn ingest_tree(&mut self, files_root: &Path, tree: &HubTree) {
        self.windows = windows_mode(files_root) || path_looks_windows(Path::new(&tree.owner_folder));
        let prefix = owner_rel_prefix(files_root, tree, self.windows);
        if let Some(prefix) = prefix.as_ref() {
            self.inner.retain(|key, _| key != prefix && !key.starts_with(&format!("{prefix}/")));
        }
        for (key, name) in group_pairs(files_root, tree, self.windows) {
            self.inner.insert(key, name);
        }
    }

    pub fn context_for_path(&self, files_root: &Path, path: &Path) -> Option<String> {
        let key = rel_key(files_root, path, self.windows || windows_mode(files_root))?;
        self.inner.get(&key).cloned().filter(|name| !name.is_empty())
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }
}

/// Owner of `path` when it sits in a project or class folder. `None` outside
/// the files root, or when no cached `ownerFolder` / `localFolder` matches.
pub fn resolve_owner(
    path: &Path,
    files_root: &Path,
    projects: &[HubOwner],
    classes: &[HubOwner],
) -> Option<ResolvedOwner> {
    let windows = windows_mode(files_root) || windows_mode(path);
    resolve_owner_with(path, files_root, projects, classes, windows)
}

/// True when `path` is the project or class folder itself (the v1 overlay root).
pub fn is_owner_root(path: &Path, owner: &ResolvedOwner) -> bool {
    let windows = windows_mode(path) || windows_mode(&owner.owner_folder);
    path_key(path, windows) == path_key(&owner.owner_folder, windows)
}

/// Absolute folder Mosaic uses for `owner`, from `ownerFolder` or `localFolder`.
pub fn owner_folder_path(owner: &HubOwner, files_root: &Path) -> Option<PathBuf> {
    let absolute = owner.owner_folder.trim();
    if !absolute.is_empty() {
        return Some(PathBuf::from(absolute));
    }
    let local = owner.local_folder.trim().trim_matches(['/', '\\']);
    if local.is_empty() {
        None
    } else {
        Some(join_under(files_root, local))
    }
}

/// Walk `tree.groups` then `tree.loose`, match disk entries by normalized
/// absolute path, and append disk files the tree never named.
pub fn merge_listing(owner_folder: &Path, disk_entries: &[Entry], tree: &HubTree) -> MergedListing {
    let windows = windows_mode(owner_folder) || path_looks_windows(Path::new(&tree.owner_folder));
    let mut disk_at: HashMap<String, usize> = HashMap::new();
    for (i, entry) in disk_entries.iter().enumerate() {
        let abs = owner_folder.join(&*entry.name);
        disk_at.entry(path_key(&abs, windows)).or_insert(i);
    }
    let mut used = vec![false; disk_entries.len()];
    let mut seen_hub_path: HashSet<String> = HashSet::new();
    let mut rows = Vec::new();

    for group in &tree.groups {
        push_block(&mut rows, group.name.trim(), &group.items, owner_folder, disk_entries, &disk_at, &mut used, &mut seen_hub_path, windows);
    }
    let loose_name = {
        let name = tree.loose.name.trim();
        if name.is_empty() { "Loose items" } else { name }
    };
    push_block(&mut rows, loose_name, &tree.loose.items, owner_folder, disk_entries, &disk_at, &mut used, &mut seen_hub_path, windows);

    for (i, entry) in disk_entries.iter().enumerate() {
        if !used[i] {
            rows.push(MergedRow::Item { entry: entry.clone(), meta: None });
        }
    }
    MergedListing { rows }
}

/// Synthetic or name-only listing row for a hub item that has no disk match.
pub fn hub_item_to_entry(item: &HubTreeItem) -> Entry {
    let name = item_name(item);
    let kind = item_kind(item);
    let mut attrs = 0u32;
    if kind == EntryKind::Dir {
        attrs |= attrs::DIRECTORY;
    }
    let mut entry = Entry::new(&name, kind, 0, iso_to_unix_ms(item.modified.as_deref().unwrap_or("")), 0, attrs);
    if item.is_drive_shortcut || item.source.eq_ignore_ascii_case("drive") {
        entry.link = true;
    }
    entry
}

/// `relative_key` → group name for every hub item that has an `absolutePath`.
pub fn group_map_from_tree(files_root: &Path, tree: &HubTree) -> HashMap<String, String> {
    let windows = windows_mode(files_root) || path_looks_windows(Path::new(&tree.owner_folder));
    group_pairs(files_root, tree, windows).into_iter().collect()
}

fn resolve_owner_with(
    path: &Path,
    files_root: &Path,
    projects: &[HubOwner],
    classes: &[HubOwner],
    windows: bool,
) -> Option<ResolvedOwner> {
    let path = existing_path(path);
    let files_root = existing_path(files_root);
    let rel = rel_key(&files_root, &path, windows)?;
    let first = rel.split('/').next().unwrap_or("");
    let (owner_type, owners) = if first.eq_ignore_ascii_case("projects") {
        (OwnerType::Project, projects)
    } else if first.eq_ignore_ascii_case("classes") {
        (OwnerType::Class, classes)
    } else {
        return None;
    };
    if rel == "projects" || rel == "classes" || first.is_empty() {
        return None;
    }

    let mut best: Option<(usize, ResolvedOwner)> = None;
    for owner in owners {
        let Some(folder) = owner_folder_path(owner, &files_root) else { continue };
        if owner.id.trim().is_empty() {
            continue;
        }
        let folder = existing_path(&folder);
        if !under_or_eq(&path, &folder, windows) {
            continue;
        }
        let len = path_key(&folder, windows).len();
        let resolved = ResolvedOwner {
            owner_type,
            owner_id: owner.id.clone(),
            owner_folder: folder,
        };
        match &best {
            Some((best_len, _)) if *best_len >= len => {}
            _ => best = Some((len, resolved)),
        }
    }
    best.map(|(_, owner)| owner)
}

fn push_block(
    rows: &mut Vec<MergedRow>,
    header: &str,
    items: &[HubTreeItem],
    owner_folder: &Path,
    disk_entries: &[Entry],
    disk_at: &HashMap<String, usize>,
    used: &mut [bool],
    seen_hub_path: &mut HashSet<String>,
    windows: bool,
) {
    let mut block = Vec::new();
    for item in items {
        if let Some(row) = place_item(item, owner_folder, disk_entries, disk_at, used, seen_hub_path, windows) {
            block.push(row);
        }
    }
    if block.is_empty() {
        return;
    }
    if !header.is_empty() {
        rows.push(MergedRow::Header(header.to_string()));
    }
    rows.extend(block);
}

fn place_item(
    item: &HubTreeItem,
    owner_folder: &Path,
    disk_entries: &[Entry],
    disk_at: &HashMap<String, usize>,
    used: &mut [bool],
    seen_hub_path: &mut HashSet<String>,
    windows: bool,
) -> Option<MergedRow> {
    let abs = item_abs_path(item, owner_folder);
    if let Some(abs) = abs.as_ref() {
        let key = path_key(abs, windows);
        if !seen_hub_path.insert(key.clone()) {
            return None;
        }
        if let Some(&i) = disk_at.get(&key) {
            used[i] = true;
            let mut entry = disk_entries[i].clone();
            if item.is_drive_shortcut || item.source.eq_ignore_ascii_case("drive") {
                entry.link = true;
            }
            return Some(MergedRow::Item { entry, meta: Some(row_meta(item)) });
        }
    } else if item.name.trim().is_empty() && item.id.trim().is_empty() {
        return None;
    }
    Some(MergedRow::Item { entry: hub_item_to_entry(item), meta: Some(row_meta(item)) })
}

fn row_meta(item: &HubTreeItem) -> HubRowMeta {
    HubRowMeta {
        open_url: item.open_url.clone().filter(|s| !s.trim().is_empty()),
        hub_id: item.id.clone(),
        source: item.source.clone(),
        is_drive_shortcut: item.is_drive_shortcut || item.source.eq_ignore_ascii_case("drive"),
        mime_type: item.mime_type.clone().filter(|s| !s.trim().is_empty()),
    }
}

fn item_abs_path(item: &HubTreeItem, owner_folder: &Path) -> Option<PathBuf> {
    let raw = item.absolute_path.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() || path_looks_windows(&path) {
        Some(path)
    } else {
        Some(owner_folder.join(path))
    }
}

fn item_name(item: &HubTreeItem) -> String {
    let name = item.name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    if let Some(abs) = item.absolute_path.as_deref() {
        if let Some(file) = Path::new(abs).file_name().and_then(|n| n.to_str()) {
            if !file.is_empty() {
                return file.to_string();
            }
        }
        let trimmed = abs.trim_end_matches(['/', '\\']);
        if let Some(file) = trimmed.rsplit(['/', '\\']).next() {
            if !file.is_empty() {
                return file.to_string();
            }
        }
    }
    item.id.clone()
}

fn item_kind(item: &HubTreeItem) -> EntryKind {
    let kind = item.kind.trim();
    if kind.eq_ignore_ascii_case("folder") || kind.eq_ignore_ascii_case("dir") || kind.eq_ignore_ascii_case("directory") {
        EntryKind::Dir
    } else {
        EntryKind::File
    }
}

fn group_pairs(files_root: &Path, tree: &HubTree, windows: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for group in &tree.groups {
        let name = group.name.trim();
        if name.is_empty() {
            continue;
        }
        push_group_items(&mut out, files_root, &group.items, name, windows);
    }
    let loose = {
        let name = tree.loose.name.trim();
        if name.is_empty() { "Loose items" } else { name }
    };
    push_group_items(&mut out, files_root, &tree.loose.items, loose, windows);
    out
}

fn push_group_items(
    out: &mut Vec<(String, String)>,
    files_root: &Path,
    items: &[HubTreeItem],
    group: &str,
    windows: bool,
) {
    for item in items {
        let Some(raw) = item.absolute_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Some(key) = rel_key(files_root, Path::new(raw), windows) {
            if !key.is_empty() {
                out.push((key, group.to_string()));
            }
        }
    }
}

fn owner_rel_prefix(files_root: &Path, tree: &HubTree, windows: bool) -> Option<String> {
    let folder = tree.owner_folder.trim();
    if folder.is_empty() {
        return None;
    }
    rel_key(files_root, Path::new(folder), windows)
}

fn rel_key(root: &Path, abs: &Path, windows: bool) -> Option<String> {
    if let Some(key) = crate::paths::relative_key_with(root, abs, windows) {
        return Some(key);
    }
    let root_k = path_key(root, windows);
    let abs_k = path_key(abs, windows);
    if abs_k == root_k {
        return Some(String::new());
    }
    let prefix = format!("{root_k}/");
    abs_k.strip_prefix(&prefix).map(|rel| map_key(rel, windows))
}

fn under_or_eq(path: &Path, folder: &Path, windows: bool) -> bool {
    let path_k = path_key(path, windows);
    let folder_k = path_key(folder, windows);
    path_k == folder_k || path_k.starts_with(&format!("{folder_k}/"))
}

fn path_key(path: &Path, windows: bool) -> String {
    let normalized = rf_core::addrcmd::normalize_lexical(path);
    let mut key = strip_verbatim(&normalized).replace('\\', "/");
    while key.contains("//") {
        key = key.replace("//", "/");
    }
    while key.ends_with('/') && key.len() > 1 {
        key.pop();
    }
    if windows {
        key = key.to_lowercase();
    }
    key
}

fn strip_verbatim(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

fn existing_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|p| PathBuf::from(strip_verbatim(&p)))
        .unwrap_or_else(|_| rf_core::addrcmd::normalize_lexical(path))
}

fn join_under(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for part in rel.split(['/', '\\']) {
        if !part.is_empty() && part != "." {
            out.push(part);
        }
    }
    out
}

fn windows_mode(path: &Path) -> bool {
    cfg!(windows) || path_looks_windows(path)
}

fn path_looks_windows(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    raw.contains('\\') || (raw.len() >= 2 && raw.as_bytes()[1] == b':' && raw.as_bytes()[0].is_ascii_alphabetic())
}

/// RFC 3339 / ISO-8601 to Unix milliseconds. Unknown or empty text is 0.
fn iso_to_unix_ms(raw: &str) -> i64 {
    let raw = raw.trim();
    if raw.is_empty() {
        return 0;
    }
    let (date, rest) = match raw.split_once('T').or_else(|| raw.split_once(' ')) {
        Some(pair) => pair,
        None => return 0,
    };
    let mut date_parts = date.split('-');
    let year: i32 = date_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let month: u32 = date_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let day: u32 = date_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return 0;
    }

    let (time, offset_min) = split_offset(rest);
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minute: i64 = time_parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let sec_raw = time_parts.next().unwrap_or("0");
    let (sec_str, frac) = sec_raw.split_once('.').unwrap_or((sec_raw, ""));
    let second: i64 = sec_str.parse().unwrap_or(0);
    let mut millis = 0i64;
    for (i, ch) in frac.chars().take(3).enumerate() {
        if let Some(d) = ch.to_digit(10) {
            millis += (d as i64) * 10i64.pow(2 - i as u32);
        }
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86400 + hour * 3600 + minute * 60 + second - offset_min * 60;
    secs * 1000 + millis
}

fn split_offset(rest: &str) -> (&str, i64) {
    if let Some(time) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        return (time, 0);
    }
    if let Some(idx) = rest.rfind(['+', '-']) {
        if idx > 0 {
            let (time, off) = rest.split_at(idx);
            return (time, parse_offset(off));
        }
    }
    (rest, 0)
}

fn parse_offset(raw: &str) -> i64 {
    let sign = if raw.starts_with('-') { -1 } else { 1 };
    let body = raw.trim_start_matches(['+', '-']);
    let (h, m) = if let Some((h, m)) = body.split_once(':') {
        (h.parse::<i64>().unwrap_or(0), m.parse::<i64>().unwrap_or(0))
    } else if body.len() == 4 {
        (body[..2].parse().unwrap_or(0), body[2..].parse().unwrap_or(0))
    } else {
        (body.parse().unwrap_or(0), 0)
    };
    sign * (h * 60 + m)
}

/// Days since Unix epoch. Howard Hinnant's civil-from-days inverse.
fn days_from_civil(mut year: i32, month: u32, day: u32) -> i64 {
    year -= i32::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = (year - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era as i64) * 146097 + doe as i64 - 719468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{parse_classes, parse_projects, parse_tree};
    use rf_core::EntryKind;
    use std::fs;

    const TREE: &str = include_str!("../tests/fixtures/hub_tree.json");
    const PROJECTS: &str = include_str!("../tests/fixtures/hub_projects.json");
    const CLASSES: &str = include_str!("../tests/fixtures/hub_classes.json");

    fn disk_file(name: &str, size: u64) -> Entry {
        Entry::new(name, EntryKind::File, size, 42, 0, 0)
    }

    #[test]
    fn resolve_project_and_class_from_owner_folder() {
        let projects = parse_projects(PROJECTS).unwrap();
        let classes = parse_classes(CLASSES).unwrap();
        let root = Path::new(r"C:\Users\me\Documents\Mosaic");

        let alpha = Path::new(r"C:\Users\me\Documents\Mosaic\Projects\Alpha");
        let owner = resolve_owner(alpha, root, &projects, &classes).unwrap();
        assert_eq!(owner.owner_type, OwnerType::Project);
        assert_eq!(owner.owner_id, "p-alpha");
        assert!(is_owner_root(alpha, &owner));

        let nested = Path::new(r"C:\Users\me\Documents\Mosaic\Projects\Alpha\Work");
        let nested_owner = resolve_owner(nested, root, &projects, &classes).unwrap();
        assert_eq!(nested_owner.owner_id, "p-alpha");
        assert!(!is_owner_root(nested, &nested_owner));

        let class = Path::new(r"C:\Users\me\Documents\Mosaic\Classes\CS101");
        let class_owner = resolve_owner(class, root, &projects, &classes).unwrap();
        assert_eq!(class_owner.owner_type, OwnerType::Class);
        assert_eq!(class_owner.owner_id, "101");
        assert!(is_owner_root(class, &class_owner));
    }

    #[test]
    fn resolve_uses_local_folder_when_owner_folder_is_missing() {
        let projects = parse_projects(PROJECTS).unwrap();
        let root = Path::new(r"C:\Users\me\Documents\Mosaic");
        let beta = Path::new(r"C:\Users\me\Documents\Mosaic\Projects\Beta");
        let owner = resolve_owner(beta, root, &projects, &[]).unwrap();
        assert_eq!(owner.owner_id, "p-beta");
        assert!(is_owner_root(beta, &owner));
    }

    #[test]
    fn resolve_windows_paths_ignore_case_and_slash() {
        let projects = parse_projects(PROJECTS).unwrap();
        let root = Path::new(r"C:\Users\me\Documents\Mosaic");
        let mixed = Path::new("C:/Users/me/Documents/Mosaic/Projects/ALPHA");
        let owner = resolve_owner(mixed, root, &projects, &[]).unwrap();
        assert_eq!(owner.owner_id, "p-alpha");
        assert!(is_owner_root(mixed, &owner));
    }

    #[test]
    fn resolve_rejects_files_root_and_paths_outside() {
        let projects = parse_projects(PROJECTS).unwrap();
        let classes = parse_classes(CLASSES).unwrap();
        let root = Path::new(r"C:\Users\me\Documents\Mosaic");
        assert!(resolve_owner(root, root, &projects, &classes).is_none());
        assert!(resolve_owner(Path::new(r"C:\Users\me\Documents\Mosaic\Projects"), root, &projects, &classes).is_none());
        assert!(resolve_owner(Path::new(r"C:\Users\me\Documents\elsewhere"), root, &projects, &classes).is_none());
        assert!(resolve_owner(Path::new(r"C:\Users\me\Documents\Mosaic\Tasks\Errand"), root, &projects, &classes).is_none());
    }

    #[test]
    fn merge_keeps_hub_order_synthesizes_drive_rows_and_appends_disk_extras() {
        let dir = tempfile::tempdir().unwrap();
        let owner = dir.path().join("Alpha");
        fs::create_dir_all(&owner).unwrap();
        let notes = owner.join("notes.md");
        let loose = owner.join("loose.txt");
        let extra = owner.join("ReadingPack.pdf");
        fs::write(&notes, b"n").unwrap();
        fs::write(&loose, b"l").unwrap();
        fs::write(&extra, b"r").unwrap();

        let mut tree = parse_tree(TREE).unwrap();
        tree.owner_folder = owner.to_string_lossy().into_owned();
        tree.groups[0].items[0].absolute_path = Some(notes.to_string_lossy().into_owned());
        tree.loose.items[0].absolute_path = Some(loose.to_string_lossy().into_owned());

        let disk = vec![disk_file("notes.md", 11), disk_file("loose.txt", 7), disk_file("ReadingPack.pdf", 99)];
        let merged = merge_listing(&owner, &disk, &tree);

        let headers: Vec<_> = merged
            .rows
            .iter()
            .filter_map(|row| match row {
                MergedRow::Header(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(headers, ["Work", "Loose items"]);

        let entries = merged.entries();
        let names: Vec<_> = entries.iter().map(|e| e.name.to_string()).collect();
        assert_eq!(names, ["notes.md", "Budget", "loose.txt", "ReadingPack.pdf"]);

        assert_eq!(entries[0].size, 11, "disk stats win for a matched local file");
        assert!(!entries[0].link);
        assert!(entries[1].link, "Drive shortcut is marked as a link");
        assert_eq!(entries[1].modified_ms, iso_to_unix_ms("2026-12-21T09:00:00.000Z"));
        assert_eq!(entries[3].size, 99);

        let meta = merged.meta();
        assert_eq!(meta[0].as_ref().unwrap().hub_id, "f-notes");
        assert!(meta[1].as_ref().unwrap().is_drive_shortcut);
        assert_eq!(meta[1].as_ref().unwrap().open_url.as_deref(), Some("https://docs.google.com/spreadsheets/d/sheet-1"));
        assert_eq!(
            meta[1].as_ref().unwrap().mime_type.as_deref(),
            Some("application/vnd.google-apps.spreadsheet")
        );
        assert!(meta[3].is_none());
    }

    #[test]
    fn drive_list_icon_ext_prefers_mime_and_falls_back_to_open_url() {
        assert_eq!(
            drive_list_icon_ext(Some("application/vnd.google-apps.document"), None),
            Some("gdoc")
        );
        assert_eq!(
            drive_list_icon_ext(None, Some("https://docs.google.com/spreadsheets/d/x")),
            Some("gsheet")
        );
        assert_eq!(drive_list_icon_ext(Some("application/pdf"), None), Some("pdf"));
        assert_eq!(drive_list_icon_ext(None, Some("https://example.com/page")), None);
    }

    #[test]
    fn merge_dedupes_the_same_absolute_path() {
        let owner = Path::new("/tmp/mosaic-alpha");
        let mut tree = parse_tree(TREE).unwrap();
        tree.owner_folder = owner.to_string_lossy().into_owned();
        tree.groups[0].items[0].absolute_path = Some("/tmp/mosaic-alpha/notes.md".into());
        tree.loose.items[0].absolute_path = Some("/tmp/mosaic-alpha/notes.md".into());
        let disk = vec![disk_file("notes.md", 3)];
        let merged = merge_listing(owner, &disk, &tree);
        let names: Vec<_> = merged.entries().iter().map(|e| e.name.to_string()).collect();
        assert_eq!(names, ["notes.md", "Budget"]);
    }

    #[test]
    fn group_map_uses_relative_keys_and_loose_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Mosaic");
        let owner = root.join("Projects").join("Alpha");
        fs::create_dir_all(&owner).unwrap();
        let notes = owner.join("notes.md");
        let loose = owner.join("loose.txt");

        let mut tree = parse_tree(TREE).unwrap();
        tree.owner_folder = owner.to_string_lossy().into_owned();
        tree.groups[0].items[0].absolute_path = Some(notes.to_string_lossy().into_owned());
        tree.loose.items[0].absolute_path = Some(loose.to_string_lossy().into_owned());

        let map = group_map_from_tree(&root, &tree);
        let notes_key = crate::paths::relative_key(&root, &notes).unwrap();
        let loose_key = crate::paths::relative_key(&root, &loose).unwrap();
        assert_eq!(map.get(&notes_key).map(String::as_str), Some("Work"));
        assert_eq!(map.get(&loose_key).map(String::as_str), Some("Loose items"));
        assert_eq!(map.len(), 2, "Drive shortcuts have no path and stay out of the map");

        let mut live = HubGroupMap::new();
        live.ingest_tree(&root, &tree);
        assert_eq!(live.context_for_path(&root, &notes).as_deref(), Some("Work"));
        assert_eq!(live.context_for_path(&root, &loose).as_deref(), Some("Loose items"));
        assert_eq!(live.context_for_path(&root, &owner.join("missing.txt")), None);
    }

    #[test]
    fn iso_modified_reads_zulu_and_offset() {
        assert_eq!(iso_to_unix_ms("1970-01-01T00:00:00.000Z"), 0);
        assert_eq!(iso_to_unix_ms("2026-12-21T09:00:00.000Z"), 1_797_843_600_000);
        assert_eq!(iso_to_unix_ms("2026-12-21T10:00:00+01:00"), 1_797_843_600_000);
        assert_eq!(iso_to_unix_ms(""), 0);
        assert_eq!(iso_to_unix_ms("not-a-date"), 0);
    }

    #[test]
    fn hub_item_to_entry_folder_and_drive() {
        let folder = HubTreeItem { name: "Work".into(), kind: "folder".into(), ..Default::default() };
        let entry = hub_item_to_entry(&folder);
        assert_eq!(entry.kind, EntryKind::Dir);
        assert!(!entry.link);

        let drive = HubTreeItem {
            name: "Budget".into(),
            kind: "file".into(),
            source: "drive".into(),
            is_drive_shortcut: true,
            modified: Some("2026-12-21T09:00:00.000Z".into()),
            ..Default::default()
        };
        let entry = hub_item_to_entry(&drive);
        assert!(entry.link);
        assert_eq!(&*entry.ext, "");
        assert_eq!(entry.modified_ms, 1_797_843_600_000);
    }
}
