//! Process-wide Mosaic index.
//!
//! With no hub token, the SQLite file is reloaded when its mtime (or WAL) changes.
//! A non-empty token (`MosaicConfig::api_token`, else `MOSAIC_LOCAL_API_TOKEN`) is
//! the source of truth: this module does not open `dev.db`, and group names come
//! from hub trees cached in memory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::RwLock;

use crate::hub::{HubClient, OwnerType};
use crate::index::{db_mtime, MosaicIndex};
use crate::merge::HubGroupMap;
use crate::paths::{files_root, relative_key, resolve_database_path};
use crate::MosaicConfig;

/// After a hub error, skip the network for this long so Home and HyperSearch
/// (which look up a group per row) do not each wait on the 5s HTTP timeout.
const HUB_RETRY: Duration = Duration::from_secs(60);

struct Cache {
    config: MosaicConfig,
    files_root: PathBuf,
    db_path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    index: MosaicIndex,
    loaded: bool,
    hub: Option<Arc<HubClient>>,
    hub_url: String,
    hub_token: String,
    groups: HubGroupMap,
    /// Owners whose tree is already in `groups`. A path the tree did not name
    /// must not fetch again on every lookup.
    hub_owners: HashSet<(OwnerType, String)>,
    hub_backoff_until: Option<Instant>,
    generation: u64,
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
            hub: None,
            hub_url: String::new(),
            hub_token: String::new(),
            groups: HubGroupMap::new(),
            hub_owners: HashSet::new(),
            hub_backoff_until: None,
            generation: 0,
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
    cache.db_path = None;
    cache.hub = None;
    cache.hub_url.clear();
    cache.hub_token.clear();
    cache.groups.clear();
    cache.hub_owners.clear();
    cache.hub_backoff_until = None;
    cache.generation = cache.generation.wrapping_add(1);
}

pub fn context_for_path(path: &Path) -> Option<String> {
    if hub_auth_configured() {
        return context_from_hub(path);
    }
    refresh_if_needed();
    let cache = CACHE.read();
    let key = relative_key(&cache.files_root, path)?;
    cache.index.context_for_rel(&key)
}

#[cfg(test)]
pub fn force_reload() {
    let mut cache = CACHE.write();
    cache.loaded = false;
    cache.groups.clear();
    cache.hub_owners.clear();
    cache.hub_backoff_until = None;
    if let Some(hub) = cache.hub.as_ref() {
        hub.invalidate();
    }
    if hub_token_of(&cache.config).is_empty() {
        reload_locked(&mut cache);
    } else {
        cache.files_root = files_root(&cache.config.files_root);
        cache.db_path = None;
        cache.index = MosaicIndex::empty();
        cache.loaded = true;
    }
}

/// Test hook: `Some` only after the SQLite path has resolved a database file.
#[cfg(test)]
pub fn resolved_database_path() -> Option<PathBuf> {
    CACHE.read().db_path.clone()
}

fn hub_auth_configured() -> bool {
    let cache = CACHE.read();
    !hub_token_of(&cache.config).is_empty()
}

fn hub_token_of(config: &MosaicConfig) -> String {
    let from_config = config.api_token.trim();
    if !from_config.is_empty() {
        return from_config.to_string();
    }
    std::env::var("MOSAIC_LOCAL_API_TOKEN").unwrap_or_default().trim().to_string()
}

fn hub_url_of(config: &MosaicConfig) -> String {
    let from_config = config.app_url.trim();
    if !from_config.is_empty() {
        return from_config.to_string();
    }
    std::env::var("MOSAIC_APP_URL").unwrap_or_default()
}

fn context_from_hub(path: &Path) -> Option<String> {
    let (client, root, generation) = prepare_hub()?;
    if relative_key(&root, path).is_none() {
        return None;
    }
    if let Some(name) = lookup_hub(&root, path) {
        return Some(name);
    }
    if hub_backing_off() {
        return None;
    }

    let owner = match client.resolve_owner(path, &root) {
        Ok(owner) => owner,
        Err(_) => {
            note_hub_failure(generation);
            return None;
        }
    };
    let Some(owner) = owner else {
        return None;
    };
    let key = (owner.owner_type, owner.owner_id.clone());
    if owner_already_loaded(generation, &key) {
        return lookup_hub(&root, path);
    }

    let tree = match client.tree(owner.owner_type, &owner.owner_id, false) {
        Ok(tree) => tree,
        Err(_) => {
            note_hub_failure(generation);
            return None;
        }
    };
    ingest_hub_tree(generation, &root, &key, &tree);
    lookup_hub(&root, path)
}

fn prepare_hub() -> Option<(Arc<HubClient>, PathBuf, u64)> {
    let mut cache = CACHE.write();
    let token = hub_token_of(&cache.config);
    if token.is_empty() {
        return None;
    }
    let url = hub_url_of(&cache.config);
    let root = files_root(&cache.config.files_root);
    let stale = cache.hub.is_none() || cache.hub_token != token || cache.hub_url != url || cache.files_root != root;
    if stale {
        cache.hub = Some(Arc::new(HubClient::new(url.clone(), token.clone())));
        cache.hub_token = token;
        cache.hub_url = url;
        cache.groups.clear();
        cache.hub_owners.clear();
        cache.hub_backoff_until = None;
    }
    cache.files_root = root.clone();
    // Token set: never resolve or open the SQLite file.
    cache.db_path = None;
    cache.mtime = None;
    cache.index = MosaicIndex::empty();
    cache.loaded = true;
    let client = cache.hub.clone()?;
    Some((client, root, cache.generation))
}

fn lookup_hub(root: &Path, path: &Path) -> Option<String> {
    let cache = CACHE.read();
    cache.groups.context_for_path(root, path)
}

fn hub_backing_off() -> bool {
    let cache = CACHE.read();
    cache.hub_backoff_until.is_some_and(|until| Instant::now() < until)
}

fn owner_already_loaded(generation: u64, key: &(OwnerType, String)) -> bool {
    let cache = CACHE.read();
    cache.generation == generation && cache.hub_owners.contains(key)
}

fn ingest_hub_tree(generation: u64, root: &Path, key: &(OwnerType, String), tree: &crate::hub::HubTree) {
    let mut cache = CACHE.write();
    if cache.generation != generation {
        return;
    }
    cache.groups.ingest_tree(root, tree);
    cache.hub_owners.insert(key.clone());
    cache.hub_backoff_until = None;
}

fn note_hub_failure(generation: u64) {
    let mut cache = CACHE.write();
    if cache.generation != generation {
        return;
    }
    cache.hub_backoff_until = Some(Instant::now() + HUB_RETRY);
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
