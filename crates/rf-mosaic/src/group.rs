//! Effective group for a local Mosaic file, matching the hub: grouped projects
//! use `contextGroupId` (and folder-backed `groupId` when that is empty),
//! separated projects and classes use `groupId`, and a Drive twin can supply a
//! missing group.

use crate::paths::map_key;
use crate::types::{DriveGroup, RelatedDrive, RelatedLocalFile};

/// Mosaic's Ungrouped sentinel (the hub also stores collapse state under this id).
pub const UNGROUPED_ID: &str = "__ungrouped";

/// Plan spelling; treat it as ungrouped too so a stale index cannot show a label.
const UNGROUPED_ID_ALT: &str = "__ungrouped__";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerKind {
    Project,
    Class,
    Task,
}

pub fn is_ungrouped_id(id: &str) -> bool {
    id.is_empty() || id == UNGROUPED_ID || id == UNGROUPED_ID_ALT
}

pub fn named_id(id: Option<&str>) -> Option<&str> {
    id.filter(|s| !is_ungrouped_id(s))
}

/// Group id this local row belongs to, or `None` when it is ungrouped.
pub fn effective_group_id(
    kind: OwnerKind,
    grouped: bool,
    file: &RelatedLocalFile,
    local_files: &[RelatedLocalFile],
    linked_drive: &[RelatedDrive],
    drive_groups: &[DriveGroup],
    context_groups: &[DriveGroup],
) -> Option<String> {
    match kind {
        OwnerKind::Task => None,
        OwnerKind::Class => separated_group_id(file, linked_drive),
        OwnerKind::Project if grouped => grouped_group_id(file, local_files, context_groups),
        OwnerKind::Project => separated_group_id(file, linked_drive),
    }
    .and_then(|id| {
        if is_ungrouped_id(&id) {
            None
        } else {
            Some(id)
        }
    })
    .filter(|id| display_name(kind, grouped, id, drive_groups, context_groups).is_some())
}

pub fn display_name(
    kind: OwnerKind,
    grouped: bool,
    group_id: &str,
    drive_groups: &[DriveGroup],
    context_groups: &[DriveGroup],
) -> Option<String> {
    if is_ungrouped_id(group_id) {
        return None;
    }
    let groups = if kind == OwnerKind::Project && grouped { context_groups } else { drive_groups };
    groups.iter().find(|g| g.id == group_id).map(|g| g.name.clone()).filter(|n| !n.is_empty())
}

fn separated_group_id(file: &RelatedLocalFile, linked_drive: &[RelatedDrive]) -> Option<String> {
    let local = named_id(file.group_id.as_deref()).map(str::to_string);
    if let Some(drive_id) = file.drive.as_ref().map(|d| d.id.as_str()).filter(|id| !id.is_empty()) {
        if let Some(drive) = linked_drive.iter().find(|d| d.id == drive_id) {
            // Hub source of truth: a download often keeps a null or stale local groupId.
            if local.is_none() || local.as_deref() != named_id(drive.group_id.as_deref()) {
                if let Some(from_drive) = named_id(drive.group_id.as_deref()) {
                    return Some(from_drive.to_string());
                }
                if local.is_none() {
                    return None;
                }
            }
        }
    }
    local
}

fn grouped_group_id(file: &RelatedLocalFile, local_files: &[RelatedLocalFile], context_groups: &[DriveGroup]) -> Option<String> {
    if let Some(id) = named_id(file.context_group_id.as_deref()) {
        return Some(id.to_string());
    }
    // Folder-backed locals still listed by groupId when contextGroupId is empty.
    let gid = named_id(file.group_id.as_deref())?;
    let group = context_groups.iter().find(|g| g.id == gid)?;
    let folder = group_folder(group, local_files)?;
    if is_indexed_direct_folder_child(&file.relative_path, &folder.relative_path) {
        Some(gid.to_string())
    } else {
        None
    }
}

pub fn group_folder<'a>(group: &DriveGroup, local_files: &'a [RelatedLocalFile]) -> Option<&'a RelatedLocalFile> {
    for id in folder_ids(group) {
        if let Some(file) = local_files.iter().find(|f| f.id == id) {
            return Some(file);
        }
    }
    None
}

pub fn folder_ids(group: &DriveGroup) -> Vec<&str> {
    let mut ids = Vec::new();
    if let Some(id) = group.folder_file_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        ids.push(id);
    }
    if let Some(id) = group.paired_folder_file_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

pub fn is_indexed_direct_folder_child(file_rel: &str, folder_rel: &str) -> bool {
    let folder = map_key(folder_rel, false);
    if folder.is_empty() {
        return false;
    }
    let file = map_key(file_rel, false);
    let prefix = format!("{folder}/");
    let Some(rest) = file.strip_prefix(&prefix) else {
        return false;
    };
    !rest.is_empty() && !rest.contains('/')
}

pub fn lives_under_folder(file_rel: &str, folder_rel: &str, windows: bool) -> bool {
    let folder = map_key(folder_rel, windows);
    if folder.is_empty() {
        return false;
    }
    let file = map_key(file_rel, windows);
    file == folder || file.starts_with(&format!("{folder}/"))
}
