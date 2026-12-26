//! Process-wide Mosaic index. Reloads when the SQLite file (or its WAL) mtime changes.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use parking_lot::RwLock;

use crate::index::{db_mtime, MosaicIndex};
use crate::paths::{files_root, relative_key, resolve_database_path};
use crate::MosaicConfig;

struct Cache {
    config: MosaicConfig,
    files_root: PathBuf,
    db_path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    index: MosaicIndex,
    loaded: bool,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            config: MosaicConfig::default(),
            files_root: files_root(Path::new("")),
            db_path: None,
            mtime: None,
            index: MosaicIndex::empty(),
            loaded: false,
        }
    }
}

static CACHE: LazyLock<RwLock<Cache>> = LazyLock::new(|| RwLock::new(Cache::default()));

pub fn configure(config: MosaicConfig) {
    let mut cache = CACHE.write();
    cache.config = config;
    cache.loaded = false;
    cache.mtime = None;
    cache.index = MosaicIndex::empty();
}

pub fn context_for_path(path: &Path) -> Option<String> {
    refresh_if_needed();
    let cache = CACHE.read();
    let key = relative_key(&cache.files_root, path)?;
    cache.index.context_for_rel(&key)
}

#[cfg(test)]
pub fn force_reload() {
    let mut cache = CACHE.write();
    cache.loaded = false;
    reload_locked(&mut cache);
}

fn refresh_if_needed() {
    {
        let cache = CACHE.read();
        if cache.loaded && !mtime_changed(&cache) {
            return;
        }
    }
    let mut cache = CACHE.write();
    if cache.loaded && !mtime_changed(&cache) {
        return;
    }
    reload_locked(&mut cache);
}

fn mtime_changed(cache: &Cache) -> bool {
    match &cache.db_path {
        Some(path) => db_mtime(path) != cache.mtime,
        None => resolve_database_path(&cache.config.database_path).is_some(),
    }
}

fn reload_locked(cache: &mut Cache) {
    cache.files_root = files_root(&cache.config.files_root);
    cache.db_path = resolve_database_path(&cache.config.database_path);
    cache.mtime = cache.db_path.as_ref().and_then(|p| db_mtime(p));
    cache.index = match &cache.db_path {
        Some(path) if path.is_file() => MosaicIndex::load(path),
        _ => MosaicIndex::empty(),
    };
    cache.loaded = true;
}
