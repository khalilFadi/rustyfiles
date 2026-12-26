//! Settings and environment for Mosaic group labels. The index itself lives in `rf-mosaic`.
//!
//! Empty path settings are passed through: the crate then reads `MOSAIC_FILES_ROOT`,
//! `MOSAIC_DATABASE_PATH` and `MOSAIC_INSTALL`, and falls back to Documents/Mosaic.
//! Empty hub address and token stay empty so the crate can read `MOSAIC_APP_URL` and
//! `MOSAIC_LOCAL_API_TOKEN`. A missing database is an empty index. The hub listing is off
//! until its own switch is on.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::settings::Settings;

static ENABLED: AtomicBool = AtomicBool::new(false);
static HUB_LISTING: AtomicBool = AtomicBool::new(false);

/// Remember whether labels are on, and hand the path and hub settings to the crate.
pub fn apply_from_settings(s: &Settings) {
    ENABLED.store(s.mosaic_context_enabled, Ordering::Relaxed);
    HUB_LISTING.store(s.mosaic_hub_enabled, Ordering::Relaxed);
    let config = config_from_settings(s);
    rf_mosaic::configure(config.clone());
    crate::mosaic_hub::remember(&config);
}

/// Paths and hub settings from Settings. Empty strings stay empty so the crate can apply the environment.
pub fn config_from_settings(s: &Settings) -> rf_mosaic::MosaicConfig {
    rf_mosaic::MosaicConfig {
        files_root: PathBuf::from(s.mosaic_files_root.trim()),
        database_path: PathBuf::from(s.mosaic_database_path.trim()),
        hub_enabled: s.mosaic_hub_enabled,
        app_url: s.mosaic_app_url.trim().to_string(),
        api_token: s.mosaic_local_api_token.trim().to_string(),
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Folder listing of Mosaic Context groups. Off until its own switch is on.
pub fn hub_listing_enabled() -> bool {
    HUB_LISTING.load(Ordering::Relaxed)
}

/// Named Mosaic group for `path`, or `None` when labels are off, the file is ungrouped, or Mosaic is missing.
/// With a hub token this does not wait on the network.
pub fn context_for_path(path: &Path) -> Option<String> {
    if !enabled() {
        return None;
    }
    rf_mosaic::context_for_path(path)
}

/// Load hub trees for `paths` and wait. Call from a background thread only.
pub fn prefetch_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) {
    if !enabled() {
        return;
    }
    for path in paths {
        let _ = rf_mosaic::context_for_path(path);
    }
    rf_mosaic::wait_for_hub();
}

/// Ask `cx` to redraw when a hub fetch that Home started has finished.
pub fn refresh_when_hub_ready(cx: &mut gpui::Context<crate::folder_view::FolderView>) {
    if !enabled() || !rf_mosaic::hub_fetch_pending() {
        return;
    }
    static WATCHING: AtomicBool = AtomicBool::new(false);
    if WATCHING.swap(true, Ordering::Relaxed) {
        return;
    }
    let seen = rf_mosaic::hub_revision();
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(std::time::Duration::from_millis(50)).await;
            if rf_mosaic::hub_revision() != seen || !rf_mosaic::hub_fetch_pending() {
                WATCHING.store(false, Ordering::Relaxed);
                let _ = this.update(cx, |_, cx| cx.notify());
                break;
            }
        }
    })
    .detach();
}

/// Insert a group label when neighbouring items change Mosaic group. With labels off, every item is returned as it is.
pub fn insert_breaks<T, P>(items: &[T], path: P) -> Vec<rf_mosaic::Row<T>>
where
    T: Clone,
    P: Fn(&T) -> &Path,
{
    if !enabled() {
        return items.iter().cloned().map(rf_mosaic::Row::Item).collect();
    }
    rf_mosaic::insert_breaks(items, path, context_for_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use std::sync::Mutex;

    static LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn labels_stay_off_until_the_setting_is_on() {
        let _guard = lock();
        apply_from_settings(&Settings::default());
        assert!(!enabled());
        assert!(!hub_listing_enabled());
        assert!(!config_from_settings(&Settings::default()).hub_enabled);
        assert_eq!(context_for_path(Path::new("/tmp/mosaic-off.txt")), None);
        let items = [PathBuf::from("/a"), PathBuf::from("/b")];
        let rows = insert_breaks(&items, |p| p.as_path());
        assert_eq!(rows, vec![rf_mosaic::Row::Item(PathBuf::from("/a")), rf_mosaic::Row::Item(PathBuf::from("/b"))]);

        let mut on = Settings::default();
        on.mosaic_context_enabled = true;
        on.mosaic_files_root = "  /no/such/mosaic-root  ".into();
        on.mosaic_database_path = "  /no/such/mosaic.db  ".into();
        on.mosaic_hub_enabled = true;
        on.mosaic_app_url = "  http://localhost:3000  ".into();
        on.mosaic_local_api_token = "  hub-token  ".into();
        apply_from_settings(&on);
        assert!(enabled());
        assert!(hub_listing_enabled());
        let cfg = config_from_settings(&on);
        assert_eq!(cfg.files_root, PathBuf::from("/no/such/mosaic-root"));
        assert_eq!(cfg.database_path, PathBuf::from("/no/such/mosaic.db"));
        assert!(cfg.hub_enabled);
        assert_eq!(cfg.app_url, "http://localhost:3000");
        assert_eq!(cfg.api_token, "hub-token");
        // Missing database: empty index, no error, no label.
        assert_eq!(context_for_path(Path::new("/no/such/mosaic-root/file.txt")), None);
        apply_from_settings(&Settings::default());
    }

    #[test]
    fn empty_path_settings_are_left_for_the_crate_to_fill() {
        let s = Settings::default();
        let cfg = config_from_settings(&s);
        assert!(cfg.files_root.as_os_str().is_empty());
        assert!(cfg.database_path.as_os_str().is_empty());
        assert!(!cfg.hub_enabled);
        assert!(cfg.app_url.is_empty());
        assert!(cfg.api_token.is_empty());
    }
}
