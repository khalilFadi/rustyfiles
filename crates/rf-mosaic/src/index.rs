//! Read-only load of Mosaic's Project / SchoolClass / Task JSON and the path index
//! built from it.

use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;

use rusqlite::{Connection, OpenFlags};

use crate::group::{
    display_name, effective_group_id, folder_ids, group_folder, is_ungrouped_id, lives_under_folder, OwnerKind,
};
use crate::paths::{map_key, sqlite_ro_uri};
use crate::types::{parse_drive, parse_groups, parse_local_files, DriveGroup, RelatedDrive, RelatedLocalFile};

#[derive(Clone, Debug, Default)]
pub struct MosaicIndex {
    /// Relative map key → named group. Ungrouped indexed rows are stored as `None`
    /// so a later prefix fallback cannot rename them.
    path_index: HashMap<String, Option<String>>,
    owners: Vec<Owner>,
    windows: bool,
}

#[derive(Clone, Debug)]
struct Owner {
    kind: OwnerKind,
    grouped: bool,
    mirror_group_folders: bool,
    local_folder: String,
    drive_groups: Vec<DriveGroup>,
    context_groups: Vec<DriveGroup>,
    local_files: Vec<RelatedLocalFile>,
}

impl MosaicIndex {
    pub fn empty() -> Self {
        Self { path_index: HashMap::new(), owners: Vec::new(), windows: cfg!(windows) }
    }

    pub fn load(db: &Path) -> Self {
        let mut index = Self::empty();
        let Ok(conn) = open_ro(db) else {
            return index;
        };
        index.load_projects(&conn);
        index.load_classes(&conn);
        index.load_tasks(&conn);
        index.owners.sort_by(|a, b| b.local_folder.len().cmp(&a.local_folder.len()));
        index
    }

    pub fn context_for_rel(&self, rel_key: &str) -> Option<String> {
        if rel_key.is_empty() {
            return None;
        }
        if let Some(found) = self.path_index.get(rel_key) {
            return found.clone();
        }
        let owner = self.owner_for(rel_key)?;
        if let Some(name) = self.folder_inherit(owner, rel_key) {
            return Some(name);
        }
        if owner.mirror_group_folders {
            return self.mirror_inherit(owner, rel_key);
        }
        None
    }

    fn owner_for(&self, rel_key: &str) -> Option<&Owner> {
        self.owners.iter().find(|owner| {
            !owner.local_folder.is_empty()
                && (rel_key == owner.local_folder || rel_key.starts_with(&format!("{}/", owner.local_folder)))
        })
    }

    fn folder_inherit(&self, owner: &Owner, rel_key: &str) -> Option<String> {
        let groups = owner_groups(owner);
        let mut best: Option<(usize, String)> = None;
        for file in &owner.local_files {
            let folder_key = map_key(&file.relative_path, self.windows);
            if folder_key.is_empty() || !lives_under_folder(rel_key, &folder_key, self.windows) || rel_key == folder_key {
                continue;
            }
            let Some(group) = groups.iter().find(|g| folder_ids(g).iter().any(|id| *id == file.id)) else {
                continue;
            };
            if is_ungrouped_id(&group.id) {
                continue;
            }
            let name = group.name.clone();
            if name.is_empty() {
                continue;
            }
            if best.as_ref().is_none_or(|(len, _)| folder_key.len() > *len) {
                best = Some((folder_key.len(), name));
            }
        }
        best.map(|(_, name)| name)
    }

    fn mirror_inherit(&self, owner: &Owner, rel_key: &str) -> Option<String> {
        let groups = owner_groups(owner);
        let mut best: Option<(usize, String)> = None;
        for group in groups {
            if is_ungrouped_id(&group.id) || group.name.is_empty() {
                continue;
            }
            let prefix = map_key(&format!("{}/{}", owner.local_folder, group.name), self.windows);
            if prefix.is_empty() {
                continue;
            }
            if rel_key == prefix || rel_key.starts_with(&format!("{prefix}/")) {
                if best.as_ref().is_none_or(|(len, _)| prefix.len() > *len) {
                    best = Some((prefix.len(), group.name.clone()));
                }
            }
        }
        best.map(|(_, name)| name)
    }

    fn load_projects(&mut self, conn: &Connection) {
        let sql = "SELECT id, name, localFolder, contextViewMode, mirrorGroupFolders, linkedDriveGroups, linkedContextGroups, linkedDrive, localFiles FROM Project";
        let Ok(mut stmt) = conn.prepare(sql) else {
            return;
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                row.get::<_, Option<String>>(5)?.unwrap_or_else(|| "[]".into()),
                row.get::<_, Option<String>>(6)?.unwrap_or_else(|| "[]".into()),
                row.get::<_, Option<String>>(7)?.unwrap_or_else(|| "[]".into()),
                row.get::<_, Option<String>>(8)?.unwrap_or_else(|| "[]".into()),
            ))
        });
        let Ok(rows) = rows else {
            return;
        };
        for row in rows.flatten() {
            let (local_folder, mode, mirror, drive_groups, context_groups, drive, files) = row;
            self.add_owner(
                OwnerKind::Project,
                mode == "grouped",
                mirror,
                local_folder,
                parse_groups(&drive_groups),
                parse_groups(&context_groups),
                parse_drive(&drive),
                parse_local_files(&files),
            );
        }
    }

    fn load_classes(&mut self, conn: &Connection) {
        let sql = "SELECT canvasCourseId, displayName, localFolder, linkedDriveGroups, linkedDrive, localFiles FROM SchoolClass";
        let Ok(mut stmt) = conn.prepare(sql) else {
            return;
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<String>>(3)?.unwrap_or_else(|| "[]".into()),
                row.get::<_, Option<String>>(4)?.unwrap_or_else(|| "[]".into()),
                row.get::<_, Option<String>>(5)?.unwrap_or_else(|| "[]".into()),
            ))
        });
        let Ok(rows) = rows else {
            return;
        };
        for row in rows.flatten() {
            let (local_folder, drive_groups, drive, files) = row;
            self.add_owner(
                OwnerKind::Class,
                false,
                false,
                local_folder,
                parse_groups(&drive_groups),
                Vec::new(),
                parse_drive(&drive),
                parse_local_files(&files),
            );
        }
    }

    fn load_tasks(&mut self, conn: &Connection) {
        let sql = "SELECT id, localFolder, localFiles FROM Task";
        let Ok(mut stmt) = conn.prepare(sql) else {
            return;
        };
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                row.get::<_, Option<String>>(2)?.unwrap_or_else(|| "[]".into()),
            ))
        });
        let Ok(rows) = rows else {
            return;
        };
        for row in rows.flatten() {
            let (local_folder, files) = row;
            self.add_owner(OwnerKind::Task, false, false, local_folder, Vec::new(), Vec::new(), Vec::new(), parse_local_files(&files));
        }
    }

    fn add_owner(
        &mut self,
        kind: OwnerKind,
        grouped: bool,
        mirror_group_folders: bool,
        local_folder: String,
        drive_groups: Vec<DriveGroup>,
        context_groups: Vec<DriveGroup>,
        linked_drive: Vec<RelatedDrive>,
        local_files: Vec<RelatedLocalFile>,
    ) {
        let folder_key = map_key(&local_folder, self.windows);
        for file in &local_files {
            let key = map_key(&file.relative_path, self.windows);
            if key.is_empty() {
                continue;
            }
            let group_id = effective_group_id(kind, grouped, file, &local_files, &linked_drive, &drive_groups, &context_groups);
            let name = group_id.and_then(|id| display_name(kind, grouped, &id, &drive_groups, &context_groups));
            self.path_index.insert(key, name);
        }
        // Folder rows that back a group also label the folder path itself when the
        // row's own group resolved empty (the folder is hidden in the hub list).
        let groups = if kind == OwnerKind::Project && grouped { &context_groups } else { &drive_groups };
        for group in groups {
            if is_ungrouped_id(&group.id) || group.name.is_empty() {
                continue;
            }
            if let Some(folder) = group_folder(group, &local_files) {
                let key = map_key(&folder.relative_path, self.windows);
                self.path_index.entry(key).or_insert_with(|| Some(group.name.clone()));
            }
        }
        self.owners.push(Owner {
            kind,
            grouped,
            mirror_group_folders,
            local_folder: folder_key,
            drive_groups,
            context_groups,
            local_files,
        });
    }
}

fn owner_groups(owner: &Owner) -> &[DriveGroup] {
    if owner.kind == OwnerKind::Project && owner.grouped {
        &owner.context_groups
    } else {
        &owner.drive_groups
    }
}

fn open_ro(path: &Path) -> rusqlite::Result<Connection> {
    let uri = sqlite_ro_uri(path);
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
}

pub fn db_mtime(path: &Path) -> Option<SystemTime> {
    let db = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let wal = std::fs::metadata(wal_path(path)).and_then(|m| m.modified()).ok();
    match (db, wal) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn wal_path(path: &Path) -> std::path::PathBuf {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    wal.into()
}
