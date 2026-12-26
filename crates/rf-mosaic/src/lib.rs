//! Read-only Mosaic context for rustyfiles.
//!
//! Files live under `MOSAIC_FILES_ROOT` (default `Documents/Mosaic`). Group names
//! come from Mosaic's local SQLite (`Project` / `SchoolClass` / `Task` JSON
//! columns) until a hub token is wired in. [`hub`] reads Mosaic's local Hub API
//! (`/api/local-hub`) over HTTP. [`merge`] matches a folder to a project or
//! class, merges a hub tree with a disk listing, and builds a path→group map.
//! A missing or unreadable database is an empty index; callers never see an
//! error from [`context_for_path`].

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
/// environment (`MOSAIC_FILES_ROOT`, `MOSAIC_DATABASE_PATH`, `MOSAIC_INSTALL`)
/// and then to Mosaic's defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MosaicConfig {
    pub files_root: PathBuf,
    pub database_path: PathBuf,
}

/// One display row after group labels have been inserted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row<T> {
    Break(String),
    Item(T),
}

/// Remember the files root and database path. The next [`context_for_path`]
/// reloads the index from those paths.
pub fn configure(config: MosaicConfig) {
    cache::configure(config);
}

/// Named Mosaic group for `path`, or `None` when the file is ungrouped, outside
/// the files root, or the database is missing.
pub fn context_for_path(path: &Path) -> Option<String> {
    cache::context_for_path(path)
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
        configure(MosaicConfig { files_root: root.clone(), database_path: db.clone() });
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
        });
        assert_eq!(context_for_path(&root.join("Projects/Alpha/notes.md")), None);
    }
}
