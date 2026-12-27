//! Folder listing hooks for Mosaic's local hub: owner-root overlay, Drive
//! shortcuts, and the status line when the hub is down or the token is wrong.
//!
//! HTTP runs on the listing thread. The interface only keeps the merged rows
//! and opens an `open_url` in the background.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use rf_core::Entry;
use rf_mosaic::hub::{HubClient, HubError};
use rf_mosaic::merge::{self, HubRowMeta, MergedRow, ResolvedOwner};
use rf_mosaic::MosaicConfig;

/// Hub fields kept beside each listed entry, same length as `entries`.
pub(crate) type MosaicHubMeta = HubRowMeta;

/// Project or class whose owner-root listing is on screen. Used to open Mosaic in the browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MosaicOwner {
    pub owner_type: String,
    pub owner_id: String,
}

/// What a project or class root listing should show after the hub is asked.
#[derive(Clone, Debug)]
pub(crate) struct Listing {
    pub entries: Vec<Entry>,
    pub meta: Vec<Option<MosaicHubMeta>>,
    /// Group name for each entry in `entries`. Disk-only extras are `None`.
    pub groups: Vec<Option<String>>,
    pub notice: Option<Notice>,
    /// True when the hub tree was merged. False keeps the disk listing.
    pub overlay: bool,
    /// Set when [`Self::overlay`] merged a hub tree at the owner root.
    pub owner: Option<MosaicOwner>,
}

/// Status line for a hub listing that could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    Unavailable,
    Unauthorized,
}

impl Notice {
    pub fn text(self) -> String {
        match self {
            Notice::Unavailable => crate::t!("Mosaic hub kullanılamıyor; klasör diskten listeleniyor.").to_string(),
            Notice::Unauthorized => crate::t!("Mosaic hub belirteci reddedildi. Ayarlar'daki yerel API belirtecini kontrol edin.").to_string(),
        }
    }
}

#[derive(Clone)]
struct Snap {
    enabled: bool,
    app_url: String,
    token: String,
    files_root: PathBuf,
}

impl Default for Snap {
    fn default() -> Self {
        Self { enabled: false, app_url: String::new(), token: String::new(), files_root: PathBuf::new() }
    }
}

static SNAP: Mutex<Snap> = Mutex::new(Snap { enabled: false, app_url: String::new(), token: String::new(), files_root: PathBuf::new() });
static CLIENT: Mutex<Option<(String, String, Arc<HubClient>)>> = Mutex::new(None);

/// Remember hub listing settings. Empty URL and token fall back to the environment.
pub(crate) fn remember(config: &MosaicConfig) {
    let snap = Snap {
        enabled: config.hub_enabled,
        app_url: config.app_url.clone(),
        token: config.api_token.clone(),
        files_root: config.files_root.clone(),
    };
    *SNAP.lock() = snap;
    *CLIENT.lock() = None;
}

/// Listing settings for the folder worker. Off unless the hub switch is on.
pub(crate) fn listing_on() -> bool {
    SNAP.lock().enabled
}

/// Hub client when a Bearer token is set (settings or `MOSAIC_LOCAL_API_TOKEN`).
/// HyperSearch `m` mode uses this even when folder listing is off.
pub(crate) fn hub_client_if_configured() -> Option<Arc<HubClient>> {
    let snap = SNAP.lock().clone();
    if resolved_token(&snap.token).is_empty() {
        return None;
    }
    Some(client_for(&snap))
}

/// Mosaic app URL from settings, env, or the localhost default.
pub(crate) fn hub_app_url() -> String {
    let snap = SNAP.lock().clone();
    let url = resolved_url(&snap.app_url);
    if url.trim().is_empty() {
        rf_mosaic::hub::DEFAULT_APP_URL.to_string()
    } else {
        url.trim().trim_end_matches('/').to_string()
    }
}

/// True when `path` sits under `Projects/…` or `Classes/…` and the hub listing is on.
/// The worker still asks the hub whether this folder is the owner root.
pub(crate) fn may_overlay(path: &Path) -> bool {
    if !listing_on() {
        return false;
    }
    let snap = SNAP.lock().clone();
    let root = rf_mosaic::files_root(&snap.files_root);
    let Some(rel) = rf_mosaic::relative_key(&root, path) else {
        return false;
    };
    let mut parts = rel.split('/');
    let first = parts.next().unwrap_or("");
    let second = parts.next().filter(|s| !s.is_empty());
    (first.eq_ignore_ascii_case("projects") || first.eq_ignore_ascii_case("classes")) && second.is_some()
}

/// Merge a hub tree into `disk` when `path` is a project or class root.
/// Call from the listing thread only: this talks to Mosaic.
pub(crate) fn overlay(path: &Path, disk: &[Entry]) -> Option<Listing> {
    if !may_overlay(path) {
        return None;
    }
    let snap = SNAP.lock().clone();
    let root = rf_mosaic::files_root(&snap.files_root);
    let client = client_for(&snap);
    overlay_with(&client, &root, path, disk)
}

fn overlay_with(client: &HubClient, files_root: &Path, path: &Path, disk: &[Entry]) -> Option<Listing> {
    let owner = match client.resolve_owner(path, files_root) {
        Ok(Some(owner)) => owner,
        Ok(None) => return None,
        Err(err) => return Some(fallback(disk, notice_of(&err))),
    };
    if !merge::is_owner_root(path, &owner) {
        return None;
    }
    match fetch_tree(client, &owner) {
        Ok(tree) => Some(merged(path, disk, &tree)),
        Err(err) => Some(fallback(disk, notice_of(&err))),
    }
}

fn fetch_tree(client: &HubClient, owner: &ResolvedOwner) -> Result<rf_mosaic::hub::HubTree, HubError> {
    // Entering the folder or F5 asks again. A cached tree is kept only while `generatedAt` is the same.
    client.tree(owner.owner_type, &owner.owner_id, true)
}

fn merged(path: &Path, disk: &[Entry], tree: &rf_mosaic::hub::HubTree) -> Listing {
    let merged = merge::merge_listing(path, disk, tree);
    let mut entries = Vec::new();
    let mut meta = Vec::new();
    let mut groups = Vec::new();
    let mut current: Option<String> = None;
    for row in merged.rows {
        match row {
            MergedRow::Header(name) => current = Some(name),
            MergedRow::Item { entry, meta: row_meta } => {
                groups.push(if row_meta.is_some() { current.clone() } else { None });
                entries.push(entry);
                meta.push(row_meta);
            }
        }
    }
    let owner = (!tree.owner_id.is_empty()).then(|| MosaicOwner {
        owner_type: tree.owner_type.clone(),
        owner_id: tree.owner_id.clone(),
    });
    Listing { entries, meta, groups, notice: None, overlay: true, owner }
}

fn fallback(disk: &[Entry], notice: Notice) -> Listing {
    Listing {
        entries: disk.to_vec(),
        meta: vec![None; disk.len()],
        groups: vec![None; disk.len()],
        notice: Some(notice),
        overlay: false,
        owner: None,
    }
}

fn notice_of(err: &HubError) -> Notice {
    match err {
        HubError::Unauthorized => Notice::Unauthorized,
        _ => Notice::Unavailable,
    }
}

fn client_for(snap: &Snap) -> Arc<HubClient> {
    let url = resolved_url(&snap.app_url);
    let token = resolved_token(&snap.token);
    let mut slot = CLIENT.lock();
    if let Some((have_url, have_token, client)) = slot.as_ref() {
        if have_url == &url && have_token == &token {
            return client.clone();
        }
    }
    let client = Arc::new(HubClient::new(url.clone(), token.clone()));
    *slot = Some((url, token, client.clone()));
    client
}

fn resolved_url(configured: &str) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    std::env::var("MOSAIC_APP_URL").unwrap_or_default()
}

fn resolved_token(configured: &str) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    std::env::var("MOSAIC_LOCAL_API_TOKEN").unwrap_or_default().trim().to_string()
}

/// Clone of `e` with a Drive shortcut's type extension for icon lookup only (name shown stays `e`).
pub(crate) fn entry_for_icon(e: &Entry, meta: Option<&MosaicHubMeta>) -> Entry {
    let Some(meta) = meta.filter(|m| m.is_drive_shortcut) else {
        return e.clone();
    };
    let Some(ext) = merge::drive_list_icon_ext(meta.mime_type.as_deref(), meta.open_url.as_deref()) else {
        return e.clone();
    };
    if !e.ext.is_empty() {
        return e.clone();
    }
    let mut name = e.name.to_string();
    name.push('.');
    name.push_str(ext);
    let mut icon = Entry::new(&name, e.kind, e.size, e.modified_ms, e.created_ms, e.attrs);
    icon.link = e.link;
    icon.label = e.label.clone();
    icon.cloud = e.cloud;
    icon
}

/// Drive-only rows have no file on disk: `path_of` must not invent `folder/name`.
pub(crate) fn drive_only(meta: Option<&MosaicHubMeta>, folder: Option<&Path>, name: &str) -> bool {
    let Some(meta) = meta else { return false };
    if !meta.is_drive_shortcut {
        return false;
    }
    let Some(folder) = folder else { return true };
    !folder.join(name).exists()
}

/// Open a hub URL off the interface thread (same as Settings' `open_url`).
pub(crate) fn open_url(url: String) {
    std::thread::spawn(move || {
        let _ = rf_win::shell::open(Path::new(&url));
    });
}

/// The Mosaic web app page for a project or class (settings' app URL + owner type and id).
pub(crate) fn open_owner(owner: &MosaicOwner) {
    let url = rf_mosaic::hub::owner_page_url(&hub_app_url(), &owner.owner_type, &owner.owner_id);
    open_url(url);
}

/// Activation for a hub row. `None` means the caller should open the disk path as usual.
pub(crate) fn activate(meta: Option<&MosaicHubMeta>, path: Option<&Path>, is_dir: bool) -> Option<Activate> {
    let meta = meta?;
    if meta.is_drive_shortcut {
        if let Some(url) = meta.open_url.clone().filter(|s| !s.trim().is_empty()) {
            return Some(Activate::Url(url));
        }
    }
    if let Some(path) = path {
        if is_dir {
            return Some(Activate::Folder(path.to_path_buf()));
        }
        return Some(Activate::File(path.to_path_buf()));
    }
    meta.open_url.clone().filter(|s| !s.trim().is_empty()).map(Activate::Url)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Activate {
    Url(String),
    Folder(PathBuf),
    File(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_core::EntryKind;
    use rf_mosaic::hub::{parse_tree, OwnerType};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    fn disk_file(name: &str, size: u64) -> Entry {
        Entry::new(name, EntryKind::File, size, 42, 0, 0)
    }

    #[test]
    fn merged_listing_keeps_group_names_and_drive_meta() {
        let dir = temp_dir("merged");
        let owner = dir.join("Alpha");
        fs::create_dir_all(&owner).unwrap();
        let notes = owner.join("notes.md");
        let loose = owner.join("loose.txt");
        fs::write(&notes, b"n").unwrap();
        fs::write(&loose, b"l").unwrap();
        let mut tree = parse_tree(include_str!("../../rf-mosaic/tests/fixtures/hub_tree.json")).unwrap();
        tree.owner_folder = owner.to_string_lossy().into_owned();
        tree.groups[0].items[0].absolute_path = Some(notes.to_string_lossy().into_owned());
        tree.loose.items[0].absolute_path = Some(loose.to_string_lossy().into_owned());
        let listing = merged(&owner, &[disk_file("notes.md", 11), disk_file("loose.txt", 7), disk_file("extra.pdf", 3)], &tree);
        assert!(listing.overlay);
        assert_eq!(listing.groups, [Some("Work".into()), Some("Work".into()), Some("Loose items".into()), None]);
        assert!(listing.meta[1].as_ref().unwrap().is_drive_shortcut);
        assert_eq!(listing.meta[1].as_ref().unwrap().open_url.as_deref(), Some("https://docs.google.com/spreadsheets/d/sheet-1"));
        assert!(listing.entries[1].link);
        assert!(listing.meta[3].is_none());
        assert_eq!(
            listing.owner.as_ref(),
            Some(&MosaicOwner { owner_type: "project".into(), owner_id: "p-alpha".into() })
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn entry_for_icon_adds_a_drive_shortcut_extension() {
        let row = Entry::new("Budget", EntryKind::File, 0, 0, 0, 0);
        let meta = MosaicHubMeta {
            open_url: Some("https://docs.google.com/spreadsheets/d/sheet-1".into()),
            hub_id: "drv-sheet".into(),
            source: "drive".into(),
            is_drive_shortcut: true,
            mime_type: None,
        };
        let icon = entry_for_icon(&row, Some(&meta));
        assert_eq!(&*icon.ext, "gsheet");
        assert_eq!(&*icon.name, "Budget.gsheet");
        let same = entry_for_icon(&row, None);
        assert_eq!(&*same.name, &*row.name);
        assert_eq!(&*same.ext, &*row.ext);
    }

    #[test]
    fn drive_only_has_no_disk_path_and_opens_the_url() {
        let dir = temp_dir("drive");
        let meta = MosaicHubMeta {
            open_url: Some("https://docs.google.com/spreadsheets/d/sheet-1".into()),
            hub_id: "drv-sheet".into(),
            source: "drive".into(),
            is_drive_shortcut: true,
            mime_type: Some("application/vnd.google-apps.spreadsheet".into()),
        };
        assert!(drive_only(Some(&meta), Some(&dir), "Budget"));
        fs::write(dir.join("Budget"), b"x").unwrap();
        assert!(!drive_only(Some(&meta), Some(&dir), "Budget"));
        assert_eq!(
            activate(Some(&meta), None, false),
            Some(Activate::Url("https://docs.google.com/spreadsheets/d/sheet-1".into()))
        );
        let local = MosaicHubMeta { open_url: None, hub_id: "f".into(), source: "local".into(), is_drive_shortcut: false, mime_type: None };
        assert_eq!(activate(Some(&local), Some(Path::new("/tmp/notes.md")), false), Some(Activate::File("/tmp/notes.md".into())));
        assert_eq!(activate(None, Some(Path::new("/tmp/notes.md")), false), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unauthorized_and_unavailable_become_notices() {
        assert_eq!(notice_of(&HubError::Unauthorized), Notice::Unauthorized);
        assert_eq!(notice_of(&HubError::Unavailable), Notice::Unavailable);
        assert_eq!(notice_of(&HubError::Http { status: 500, message: String::new() }), Notice::Unavailable);
    }

    #[test]
    fn owner_root_overlay_and_401_fallback_use_the_hub() {
        let dir = temp_dir("overlay");
        let root = dir.join("Mosaic");
        let owner = root.join("Projects").join("Alpha");
        fs::create_dir_all(&owner).unwrap();
        let notes = owner.join("notes.md");
        fs::write(&notes, b"n").unwrap();

        let mock = MockHub::start();
        let projects = serde_json::json!({
            "projects": [{ "id": "p-alpha", "name": "Alpha", "ownerFolder": owner.to_string_lossy() }]
        })
        .to_string();
        mock.set_route("/api/local-hub/projects", 200, &projects);
        mock.set_route("/api/local-hub/classes", 200, r#"{"classes":[]}"#);
        let tree = serde_json::json!({
            "ownerType": "project",
            "ownerId": "p-alpha",
            "ownerFolder": owner.to_string_lossy(),
            "generatedAt": "t",
            "groups": [{
                "id": "g-work",
                "name": "Work",
                "items": [
                    { "id": "f-notes", "name": "notes.md", "kind": "file", "source": "local", "absolutePath": notes.to_string_lossy(), "isDriveShortcut": false },
                    { "id": "drv-sheet", "name": "Budget", "kind": "file", "source": "drive", "isDriveShortcut": true, "openUrl": "https://docs.google.com/spreadsheets/d/sheet-1" }
                ]
            }],
            "loose": { "name": "Loose items", "items": [] }
        })
        .to_string();
        mock.set_route("/api/local-hub/tree", 200, &tree);

        let client = HubClient::new(mock.url(), "hub-token");
        let disk = [disk_file("notes.md", 4)];
        let listing = overlay_with(&client, &root, &owner, &disk).unwrap();
        assert!(listing.overlay);
        assert_eq!(listing.entries.iter().map(|e| e.name.to_string()).collect::<Vec<_>>(), ["notes.md", "Budget"]);
        assert_eq!(listing.groups[0].as_deref(), Some("Work"));

        let nested = owner.join("Work");
        fs::create_dir_all(&nested).unwrap();
        assert!(overlay_with(&client, &root, &nested, &[]).is_none());

        mock.set_route("/api/local-hub/tree", 401, r#"{"error":"Unauthorized"}"#);
        let denied = overlay_with(&HubClient::new(mock.url(), "wrong"), &root, &owner, &disk).unwrap();
        assert!(!denied.overlay);
        assert_eq!(denied.notice, Some(Notice::Unauthorized));
        assert_eq!(denied.entries.len(), 1);

        let down = overlay_with(&HubClient::new("http://127.0.0.1:1", "t"), &root, &owner, &disk).unwrap();
        assert_eq!(down.notice, Some(Notice::Unavailable));
        let _ = OwnerType::Project;
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rf-mosaic-hub-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct MockHub {
        url: String,
        routes: std::sync::Arc<Mutex<std::collections::HashMap<String, (u16, String)>>>,
        stop: std::sync::Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl MockHub {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let routes = std::sync::Arc::new(Mutex::new(std::collections::HashMap::new()));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let thread = {
                let routes = routes.clone();
                let stop = stop.clone();
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => handle_client(stream, &routes),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                            Err(_) => break,
                        }
                    }
                })
            };
            Self { url, routes, stop, thread: Some(thread) }
        }

        fn url(&self) -> &str {
            &self.url
        }

        fn set_route(&self, path: &str, status: u16, body: &str) {
            self.routes.lock().insert(path.to_string(), (status, body.to_string()));
        }
    }

    impl Drop for MockHub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn handle_client(mut stream: TcpStream, routes: &Mutex<std::collections::HashMap<String, (u16, String)>>) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        if reader.read_line(&mut first).is_err() {
            return;
        }
        let path = first.split_whitespace().nth(1).unwrap_or("");
        let path_only = path.split('?').next().unwrap_or(path);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                break;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        let (status, body) = routes.lock().get(path_only).cloned().unwrap_or((404, r#"{"error":"not found"}"#.into()));
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            _ => "Error",
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}
