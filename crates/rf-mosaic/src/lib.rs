//! Read-only Mosaic context for rustyfiles.
//!
//! Files live under `MOSAIC_FILES_ROOT` (default `Documents/Mosaic`). With no hub
//! token, group names come from Mosaic's local SQLite (`Project` / `SchoolClass` /
//! `Task` JSON columns). A non-empty token (`api_token` or `MOSAIC_LOCAL_API_TOKEN`)
//! skips `dev.db`: [`context_for_path`] reads a path→group map built from cached
//! hub trees and does not wait on the network. [`hub`] reads Mosaic's local Hub API
//! (`/api/local-hub`) over HTTP.
//! [`merge`] matches a folder to a project or class, merges a hub tree with a
//! disk listing, and builds that map. A missing or unreadable database is an
//! empty index; callers never see an error from [`context_for_path`].

mod cache;
mod group;
pub mod hub;
mod index;
pub mod merge;
mod paths;
mod types;

use std::path::{Path, PathBuf};

pub use group::UNGROUPED_ID;
pub use paths::{files_root, relative_key};

/// Paths the later settings layer will pass in. Empty fields fall back to the
/// environment (`MOSAIC_FILES_ROOT`, `MOSAIC_DATABASE_PATH`, `MOSAIC_INSTALL`,
/// `MOSAIC_APP_URL`, `MOSAIC_LOCAL_API_TOKEN`) and then to Mosaic's defaults.
/// A non-empty token is hub auth: the index does not open SQLite.
/// The hub listing stays off until `hub_enabled` is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MosaicConfig {
    pub files_root: PathBuf,
    pub database_path: PathBuf,
    /// Folder listing of Context groups. Off by default.
    pub hub_enabled: bool,
    /// Mosaic app URL. Empty uses `MOSAIC_APP_URL`, then `http://localhost:3000`.
    pub app_url: String,
    /// Bearer token for the local hub. Empty uses `MOSAIC_LOCAL_API_TOKEN`.
    pub api_token: String,
}

/// One display row after group labels have been inserted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row<T> {
    Break(String),
    Item(T),
}

/// Remember the files root, database path, and hub URL/token. The next
/// [`context_for_path`] reloads from those. A non-empty token skips SQLite.
pub fn configure(config: MosaicConfig) {
    cache::configure(config);
}

/// Named Mosaic group for `path`, or `None` when the file is ungrouped, outside
/// the files root, the database is missing, or the hub has no name for it yet.
/// With a hub token this only reads the in-memory map and may start a background
/// fetch; it does not wait on the network.
pub fn context_for_path(path: &Path) -> Option<String> {
    cache::context_for_path(path)
}

/// Bumped when a hub fetch finishes, so a caller on the interface thread can redraw.
pub fn hub_revision() -> u64 {
    cache::hub_revision()
}

/// True while a hub list or tree request is still running.
pub fn hub_fetch_pending() -> bool {
    cache::hub_fetch_pending()
}

/// Wait until in-flight hub fetches finish. Call from a background thread only.
pub fn wait_for_hub() {
    cache::wait_for_hub()
}

/// Walk `items` in the given order and insert a [`Row::Break`] when the named
/// group changes. Ungrouped items share one unnamed run and never get a label.
pub fn insert_breaks<T, P, G>(items: &[T], path: P, group: G) -> Vec<Row<T>>
where
    T: Clone,
    P: Fn(&T) -> &Path,
    G: Fn(&Path) -> Option<String>,
{
    let mut rows = Vec::with_capacity(items.len());
    let mut prev_named: Option<String> = None;
    let mut seen = false;
    for item in items {
        let named = group(path(item)).filter(|name| !name.is_empty());
        if let Some(name) = named.as_ref() {
            if !seen || prev_named.as_ref() != Some(name) {
                rows.push(Row::Break(name.clone()));
            }
        }
        prev_named = named;
        seen = true;
        rows.push(Row::Item(item.clone()));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache;
    use rusqlite::Connection;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn insert_breaks_named_transition_ungrouped_runs_and_ungrouped_to_named() {
        let items = [
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            PathBuf::from("/c"),
            PathBuf::from("/d"),
            PathBuf::from("/e"),
            PathBuf::from("/f"),
        ];
        let rows = insert_breaks(
            &items,
            |p| p.as_path(),
            |p| match p.to_str() {
                Some("/a") | Some("/b") => Some("Alpha".into()),
                Some("/e") | Some("/f") => Some("Beta".into()),
                _ => None,
            },
        );
        assert_eq!(
            rows,
            vec![
                Row::Break("Alpha".into()),
                Row::Item(PathBuf::from("/a")),
                Row::Item(PathBuf::from("/b")),
                Row::Item(PathBuf::from("/c")),
                Row::Item(PathBuf::from("/d")),
                Row::Break("Beta".into()),
                Row::Item(PathBuf::from("/e")),
                Row::Item(PathBuf::from("/f")),
            ]
        );
    }

    #[test]
    fn relative_key_windows_lowercase_equality() {
        let a = paths::map_key("Projects/Side App/Notes.md", true);
        let b = paths::map_key(r"Projects\Side App\NOTES.md", true);
        assert_eq!(a, b);
        assert_eq!(a, "projects/side app/notes.md");
        let linux_a = paths::map_key("Projects/Side App/Notes.md", false);
        let linux_b = paths::map_key("Projects/Side App/NOTES.md", false);
        assert_ne!(linux_a, linux_b);
    }

    fn write_fixture(db: &Path) {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE Project (
                id TEXT, name TEXT, localFolder TEXT, contextViewMode TEXT, mirrorGroupFolders INTEGER,
                linkedDriveGroups TEXT, linkedContextGroups TEXT, linkedDrive TEXT, localFiles TEXT
            );
            CREATE TABLE SchoolClass (
                canvasCourseId TEXT, displayName TEXT, localFolder TEXT,
                linkedDriveGroups TEXT, linkedDrive TEXT, localFiles TEXT
            );
            CREATE TABLE Task (
                id TEXT, localFolder TEXT, localFiles TEXT
            );
            "#,
        )
        .unwrap();

        let separated_groups = r#"[{"id":"g-work","name":"Work","folderFileId":"fold-work"},{"id":"__ungrouped","name":"Ungrouped"}]"#;
        let separated_files = r#"[
            {"id":"fold-work","name":"Work","mimeType":"application/vnd.google-apps.folder","relativePath":"Projects/Alpha/Work","groupId":"g-work"},
            {"id":"f-notes","name":"notes.md","mimeType":"text/markdown","relativePath":"Projects/Alpha/notes.md","groupId":"g-work"},
            {"id":"f-loose","name":"loose.txt","mimeType":"text/plain","relativePath":"Projects/Alpha/loose.txt"},
            {"id":"f-sent","name":"sent.txt","mimeType":"text/plain","relativePath":"Projects/Alpha/sent.txt","groupId":"__ungrouped"},
            {"id":"f-twin","name":"twin.docx","mimeType":"application/vnd.openxmlformats-officedocument.wordprocessingml.document","relativePath":"Projects/Alpha/twin.docx","drive":{"id":"drv-1","name":"twin.docx"}}
        ]"#;
        let separated_drive = r#"[{"id":"drv-1","name":"twin.docx","mimeType":"application/vnd.openxmlformats-officedocument.wordprocessingml.document","webViewLink":null,"groupId":"g-work"}]"#;
        conn.execute(
            "INSERT INTO Project (id, name, localFolder, contextViewMode, mirrorGroupFolders, linkedDriveGroups, linkedContextGroups, linkedDrive, localFiles)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                "p-alpha",
                "Alpha",
                "Projects/Alpha",
                "separated",
                1,
                separated_groups,
                "[]",
                separated_drive,
                separated_files
            ],
        )
        .unwrap();

        let grouped_context = r#"[{"id":"cg-docs","name":"Docs","folderFileId":"fold-docs"}]"#;
        let grouped_files = r#"[
            {"id":"fold-docs","name":"Docs","mimeType":"application/vnd.google-apps.folder","relativePath":"Projects/Beta/Docs","contextGroupId":"cg-docs"},
            {"id":"f-spec","name":"spec.md","mimeType":"text/markdown","relativePath":"Projects/Beta/spec.md","contextGroupId":"cg-docs"},
            {"id":"f-backed","name":"backed.md","mimeType":"text/markdown","relativePath":"Projects/Beta/Docs/backed.md","groupId":"cg-docs"}
        ]"#;
        conn.execute(
            "INSERT INTO Project (id, name, localFolder, contextViewMode, mirrorGroupFolders, linkedDriveGroups, linkedContextGroups, linkedDrive, localFiles)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                "p-beta",
                "Beta",
                "Projects/Beta",
                "grouped",
                0,
                "[]",
                grouped_context,
                "[]",
                grouped_files
            ],
        )
        .unwrap();

        let class_groups = r#"[{"id":"g-hw","name":"Homework"}]"#;
        let class_files = r#"[{"id":"c-hw","name":"hw.pdf","mimeType":"application/pdf","relativePath":"Classes/CS101/hw.pdf","groupId":"g-hw"}]"#;
        conn.execute(
            "INSERT INTO SchoolClass (canvasCourseId, displayName, localFolder, linkedDriveGroups, linkedDrive, localFiles)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params!["101", "CS101", "Classes/CS101", class_groups, "[]", class_files],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO Task (id, localFolder, localFiles) VALUES (?1, ?2, ?3)",
            rusqlite::params!["t1", "Tasks/Errand", r#"[{"id":"t-pic","name":"pic.jpg","mimeType":"image/jpeg","relativePath":"Tasks/Errand/pic.jpg"}]"#],
        )
        .unwrap();
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Mosaic");
        fs::create_dir_all(root.join("Projects/Alpha/Work")).unwrap();
        fs::create_dir_all(root.join("Projects/Beta/Docs")).unwrap();
        fs::create_dir_all(root.join("Classes/CS101")).unwrap();
        fs::write(root.join("Projects/Alpha/notes.md"), b"n").unwrap();
        fs::write(root.join("Projects/Alpha/loose.txt"), b"l").unwrap();
        fs::write(root.join("Projects/Alpha/Work/inside.txt"), b"i").unwrap();
        fs::write(root.join("Projects/Beta/spec.md"), b"s").unwrap();
        fs::write(root.join("Projects/Beta/Docs/backed.md"), b"b").unwrap();
        fs::write(root.join("Classes/CS101/hw.pdf"), b"h").unwrap();
        let db = dir.path().join("dev.db");
        write_fixture(&db);
        configure(MosaicConfig {
            files_root: root.clone(),
            database_path: db.clone(),
            ..Default::default()
        });
        (dir, root, db)
    }

    #[test]
    fn context_for_path_indexed_folder_backed_and_outside_root() {
        let _guard = lock();
        let (_dir, root, _db) = setup();

        assert_eq!(context_for_path(&root.join("Projects/Alpha/notes.md")).as_deref(), Some("Work"));
        assert_eq!(context_for_path(&root.join("Projects/Alpha/loose.txt")), None);
        assert_eq!(context_for_path(&root.join("Projects/Alpha/sent.txt")), None);
        assert_eq!(context_for_path(&root.join("Projects/Alpha/twin.docx")).as_deref(), Some("Work"));
        assert_eq!(context_for_path(&root.join("Projects/Beta/spec.md")).as_deref(), Some("Docs"));
        assert_eq!(context_for_path(&root.join("Projects/Beta/Docs/backed.md")).as_deref(), Some("Docs"));
        assert_eq!(context_for_path(&root.join("Classes/CS101/hw.pdf")).as_deref(), Some("Homework"));
        // Live child of the indexed Work folder, not itself a JSON row.
        assert_eq!(context_for_path(&root.join("Projects/Alpha/Work/inside.txt")).as_deref(), Some("Work"));
        // Mirrored group folder name when the row is missing from JSON.
        fs::create_dir_all(root.join("Projects/Alpha/Work")).unwrap();
        fs::write(root.join("Projects/Alpha/Work/mirror-only.txt"), b"m").unwrap();
        cache::force_reload();
        assert_eq!(context_for_path(&root.join("Projects/Alpha/Work/mirror-only.txt")).as_deref(), Some("Work"));

        let outside = root.parent().unwrap().join("elsewhere.txt");
        fs::write(&outside, b"x").unwrap();
        assert_eq!(context_for_path(&outside), None);
        assert_eq!(context_for_path(&root.join("Tasks/Errand/pic.jpg")), None);
    }

    #[test]
    fn missing_database_is_an_empty_index() {
        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Mosaic");
        fs::create_dir_all(&root).unwrap();
        configure(MosaicConfig {
            files_root: root.clone(),
            database_path: dir.path().join("no-such.db"),
            ..Default::default()
        });
        assert_eq!(context_for_path(&root.join("Projects/Alpha/notes.md")), None);
    }

    #[test]
    fn hub_token_reads_the_tree_and_does_not_open_sqlite() {
        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Mosaic");
        let alpha = root.join("Projects/Alpha");
        fs::create_dir_all(&alpha).unwrap();
        let notes = alpha.join("notes.md");
        let loose = alpha.join("loose.txt");
        fs::write(&notes, b"n").unwrap();
        fs::write(&loose, b"l").unwrap();
        let db = dir.path().join("dev.db");
        write_fixture(&db);

        let mock = MockHub::start();
        mock.set_route("/api/local-hub/projects", 200, &hub_projects_body(&root));
        mock.set_route("/api/local-hub/classes", 200, r#"{"classes":[]}"#);
        mock.set_route("/api/local-hub/tree", 200, &hub_tree_body(&alpha, &notes, &loose, "Reading"));

        configure(MosaicConfig {
            files_root: root.clone(),
            database_path: db.clone(),
            app_url: mock.url().to_string(),
            api_token: "hub-token".into(),
            ..Default::default()
        });

        // The lookup itself must return without waiting on the hub.
        let started = std::time::Instant::now();
        let _ = context_for_path(&notes);
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
        wait_for_hub();

        // SQLite would say "Work". The hub tree is the source of truth.
        assert_eq!(context_for_path(&notes).as_deref(), Some("Reading"));
        assert_eq!(context_for_path(&loose).as_deref(), Some("Loose items"));
        assert_eq!(cache::resolved_database_path(), None);
        assert_eq!(mock.last_auth().as_deref(), Some("Bearer hub-token"));
        assert_eq!(mock.hits("/api/local-hub/tree"), 1);

        // A later SQLite write must not change the hub answer, and must not open the file.
        fs::write(&db, b"not a database").unwrap();
        cache::force_reload();
        let _ = context_for_path(&notes);
        wait_for_hub();
        assert_eq!(context_for_path(&notes).as_deref(), Some("Reading"));
        assert_eq!(cache::resolved_database_path(), None);
        assert_eq!(mock.hits("/api/local-hub/tree"), 2);
    }

    #[test]
    fn hub_lookup_does_not_wait_for_a_slow_hub() {
        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Mosaic");
        let alpha = root.join("Projects/Alpha");
        fs::create_dir_all(&alpha).unwrap();
        let notes = alpha.join("notes.md");
        fs::write(&notes, b"n").unwrap();

        let mock = MockHub::start();
        mock.set_delay(std::time::Duration::from_millis(800));
        mock.set_route("/api/local-hub/projects", 200, &hub_projects_body(&root));
        mock.set_route("/api/local-hub/classes", 200, r#"{"classes":[]}"#);
        mock.set_route("/api/local-hub/tree", 200, &hub_tree_body(&alpha, &notes, &alpha.join("loose.txt"), "Reading"));

        configure(MosaicConfig {
            files_root: root.clone(),
            database_path: dir.path().join("no-such.db"),
            app_url: mock.url().to_string(),
            api_token: "hub-token".into(),
            ..Default::default()
        });

        let started = std::time::Instant::now();
        assert_eq!(context_for_path(&notes), None);
        assert!(started.elapsed() < std::time::Duration::from_millis(200), "lookup waited on the hub");
        wait_for_hub();
        assert_eq!(context_for_path(&notes).as_deref(), Some("Reading"));
        assert_eq!(cache::resolved_database_path(), None);
    }

    #[test]
    fn hub_token_does_not_fall_back_to_sqlite_when_the_hub_is_down() {
        let _guard = lock();
        let (_dir, root, db) = setup();
        configure(MosaicConfig {
            files_root: root.clone(),
            database_path: db,
            app_url: "http://127.0.0.1:1".into(),
            api_token: "hub-token".into(),
            ..Default::default()
        });
        // The fixture would label this "Work" if SQLite were opened.
        let notes = root.join("Projects/Alpha/notes.md");
        let started = std::time::Instant::now();
        assert_eq!(context_for_path(&notes), None);
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
        wait_for_hub();
        assert_eq!(context_for_path(&notes), None);
        assert_eq!(cache::resolved_database_path(), None);
    }

    #[test]
    fn no_token_keeps_the_sqlite_index() {
        let _guard = lock();
        let (_dir, root, db) = setup();
        assert_eq!(context_for_path(&root.join("Projects/Alpha/notes.md")).as_deref(), Some("Work"));
        assert_eq!(cache::resolved_database_path().as_deref(), Some(db.as_path()));
    }

    #[test]
    fn hub_token_labels_a_class_file_from_the_class_tree() {
        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Mosaic");
        let class = root.join("Classes/CS101");
        fs::create_dir_all(&class).unwrap();
        let hw = class.join("hw.pdf");
        fs::write(&hw, b"h").unwrap();

        let mock = MockHub::start();
        mock.set_route("/api/local-hub/projects", 200, r#"{"projects":[]}"#);
        mock.set_route("/api/local-hub/classes", 200, &hub_classes_body(&root));
        mock.set_route("/api/local-hub/tree", 200, &hub_class_tree_body(&class, &hw));

        configure(MosaicConfig {
            files_root: root.clone(),
            database_path: dir.path().join("no-such.db"),
            app_url: mock.url().to_string(),
            api_token: "hub-token".into(),
            ..Default::default()
        });
        let _ = context_for_path(&hw);
        wait_for_hub();
        assert_eq!(context_for_path(&hw).as_deref(), Some("Homework"));
        assert_eq!(cache::resolved_database_path(), None);
        assert!(mock.last_path().contains("ownerType=class"));
        assert!(mock.last_path().contains("ownerId=101"));
    }

    fn hub_projects_body(root: &Path) -> String {
        let alpha = root.join("Projects/Alpha");
        serde_json::json!({
            "projects": [{
                "id": "p-alpha",
                "name": "Alpha",
                "ownerFolder": alpha.to_string_lossy(),
                "localFolder": "Projects/Alpha"
            }]
        })
        .to_string()
    }

    fn hub_classes_body(root: &Path) -> String {
        let class = root.join("Classes/CS101");
        serde_json::json!({
            "classes": [{
                "canvasCourseId": "101",
                "displayName": "CS101",
                "ownerFolder": class.to_string_lossy(),
                "localFolder": "Classes/CS101"
            }]
        })
        .to_string()
    }

    fn hub_tree_body(owner: &Path, notes: &Path, loose: &Path, group: &str) -> String {
        serde_json::json!({
            "ownerType": "project",
            "ownerId": "p-alpha",
            "ownerFolder": owner.to_string_lossy(),
            "generatedAt": "2026-12-26T10:00:00.000Z",
            "groups": [{
                "id": "g-work",
                "name": group,
                "items": [{
                    "id": "f-notes",
                    "name": "notes.md",
                    "kind": "file",
                    "source": "local",
                    "absolutePath": notes.to_string_lossy(),
                    "isDriveShortcut": false
                }]
            }],
            "loose": {
                "name": "Loose items",
                "items": [{
                    "id": "f-loose",
                    "name": "loose.txt",
                    "kind": "file",
                    "source": "local",
                    "absolutePath": loose.to_string_lossy(),
                    "isDriveShortcut": false
                }]
            }
        })
        .to_string()
    }

    fn hub_class_tree_body(owner: &Path, hw: &Path) -> String {
        serde_json::json!({
            "ownerType": "class",
            "ownerId": "101",
            "ownerFolder": owner.to_string_lossy(),
            "generatedAt": "t",
            "groups": [{
                "id": "g-hw",
                "name": "Homework",
                "items": [{
                    "id": "c-hw",
                    "name": "hw.pdf",
                    "kind": "file",
                    "source": "local",
                    "absolutePath": hw.to_string_lossy()
                }]
            }],
            "loose": { "name": "Loose items", "items": [] }
        })
        .to_string()
    }

    struct MockHub {
        url: String,
        hits: std::sync::Arc<Mutex<std::collections::HashMap<String, usize>>>,
        last_auth: std::sync::Arc<Mutex<Option<String>>>,
        last_path: std::sync::Arc<Mutex<String>>,
        routes: std::sync::Arc<Mutex<std::collections::HashMap<String, (u16, String)>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        delay: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl MockHub {
        fn start() -> Self {
            use std::net::TcpListener;
            use std::sync::atomic::AtomicBool;
            use std::sync::Arc;
            use std::time::Duration;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(Mutex::new(std::collections::HashMap::new()));
            let last_auth = Arc::new(Mutex::new(None));
            let last_path = Arc::new(Mutex::new(String::new()));
            let routes = Arc::new(Mutex::new(std::collections::HashMap::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let delay = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let thread = {
                let hits = hits.clone();
                let last_auth = last_auth.clone();
                let last_path = last_path.clone();
                let routes = routes.clone();
                let stop = stop.clone();
                let delay = delay.clone();
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => handle_hub_client(stream, &hits, &last_auth, &last_path, &routes, &delay),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self { url, hits, last_auth, last_path, routes, stop, thread: Some(thread), delay }
        }

        fn set_delay(&self, delay: std::time::Duration) {
            self.delay.store(delay.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
        }

        fn url(&self) -> &str {
            &self.url
        }

        fn set_route(&self, path: &str, status: u16, body: &str) {
            self.routes.lock().unwrap().insert(path.to_string(), (status, body.to_string()));
        }

        fn hits(&self, path: &str) -> usize {
            *self.hits.lock().unwrap().get(path).unwrap_or(&0)
        }

        fn last_auth(&self) -> Option<String> {
            self.last_auth.lock().unwrap().clone()
        }

        fn last_path(&self) -> String {
            self.last_path.lock().unwrap().clone()
        }
    }

    impl Drop for MockHub {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn handle_hub_client(
        mut stream: std::net::TcpStream,
        hits: &Mutex<std::collections::HashMap<String, usize>>,
        last_auth: &Mutex<Option<String>>,
        last_path: &Mutex<String>,
        routes: &Mutex<std::collections::HashMap<String, (u16, String)>>,
        delay: &std::sync::atomic::AtomicU64,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::time::Duration;

        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first = String::new();
        if reader.read_line(&mut first).is_err() {
            return;
        }
        let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
        let path_only = path.split('?').next().unwrap_or(&path).to_string();
        let mut auth = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                break;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if line.to_ascii_lowercase().starts_with("authorization:") {
                if let Some((_, raw)) = line.split_once(':') {
                    auth = Some(raw.trim().to_string());
                }
            }
        }
        *last_auth.lock().unwrap() = auth;
        *last_path.lock().unwrap() = path;
        *hits.lock().unwrap().entry(path_only.clone()).or_insert(0) += 1;
        let wait = delay.load(std::sync::atomic::Ordering::Relaxed);
        if wait > 0 {
            std::thread::sleep(std::time::Duration::from_millis(wait));
        }
        let (status, body) = routes
            .lock()
            .unwrap()
            .get(&path_only)
            .cloned()
            .unwrap_or((404, r#"{"error":"not found"}"#.into()));
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}
