//! JSON shapes stored in Mosaic's SQLite columns. Missing fields are tolerated.

use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveGroup {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub folder_file_id: Option<String>,
    #[serde(default)]
    pub paired_folder_file_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedDrive {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub group_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveTwin {
    #[serde(default)]
    pub id: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelatedLocalFile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub relative_path: String,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub context_group_id: Option<String>,
    #[serde(default)]
    pub drive: Option<DriveTwin>,
}

pub fn parse_groups(raw: &str) -> Vec<DriveGroup> {
    parse_array::<DriveGroup>(raw)
        .into_iter()
        .filter(|g| !g.id.is_empty())
        .map(|mut g| {
            g.name = g.name.trim().to_string();
            if g.name.is_empty() {
                g.name = "Untitled group".into();
            }
            g
        })
        .collect()
}

pub fn parse_local_files(raw: &str) -> Vec<RelatedLocalFile> {
    parse_array::<RelatedLocalFile>(raw)
        .into_iter()
        .filter(|f| !f.id.is_empty() && !f.relative_path.is_empty())
        .map(|mut f| {
            f.relative_path = f.relative_path.replace('\\', "/");
            f.group_id = nonempty(f.group_id);
            f.context_group_id = nonempty(f.context_group_id);
            if f.drive.as_ref().is_some_and(|d| d.id.is_empty()) {
                f.drive = None;
            }
            f
        })
        .collect()
}

pub fn parse_drive(raw: &str) -> Vec<RelatedDrive> {
    parse_array::<RelatedDrive>(raw)
        .into_iter()
        .filter(|f| !f.id.is_empty())
        .map(|mut f| {
            f.group_id = nonempty(f.group_id);
            f
        })
        .collect()
}

fn parse_array<T: for<'de> Deserialize<'de>>(raw: &str) -> Vec<T> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<T>>(trimmed).unwrap_or_default()
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let t = s.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    })
}
