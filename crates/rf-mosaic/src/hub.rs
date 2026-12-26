//! Read-only client for Mosaic's local Hub API (`{app}/api/local-hub`).
//!
//! Projects and classes are cached for about a minute. A tree is kept until the
//! caller asks to refresh, or until a refresh returns a different `generatedAt`.
//! Connect failures and HTTP 503 are [`HubError::Unavailable`]; HTTP 401 is
//! [`HubError::Unauthorized`]. Owner matching and listing merge live in
//! [`crate::merge`]. This module does not open SQLite.

use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;

/// Default Mosaic URL when neither a setting nor `MOSAIC_APP_URL` is set.
pub const DEFAULT_APP_URL: &str = "http://localhost:3000";

const LIST_TTL: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const BODY_MAX: u64 = 8 << 20;

/// Project or class. Query values match Mosaic (`ownerType=project|class`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OwnerType {
    Project,
    Class,
}

impl OwnerType {
    pub fn as_str(self) -> &'static str {
        match self {
            OwnerType::Project => "project",
            OwnerType::Class => "class",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "project" => Some(OwnerType::Project),
            "class" => Some(OwnerType::Class),
            _ => None,
        }
    }
}

/// Why a hub request did not return a payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubError {
    /// Mosaic is not running, timed out, or answered 503.
    Unavailable,
    /// Missing or wrong Bearer token (HTTP 401).
    Unauthorized,
    /// Another HTTP status, with the response body when it is short.
    Http { status: u16, message: String },
    /// The body was not the JSON this client expects.
    Decode(String),
}

impl std::fmt::Display for HubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HubError::Unavailable => write!(f, "Mosaic local hub is unavailable"),
            HubError::Unauthorized => write!(f, "Mosaic local hub rejected the token"),
            HubError::Http { status, message } if message.is_empty() => write!(f, "HTTP {status}"),
            HubError::Http { status, message } => write!(f, "HTTP {status}: {message}"),
            HubError::Decode(message) => write!(f, "hub JSON: {message}"),
        }
    }
}

impl std::error::Error for HubError {}

/// One project or class from `GET /projects` or `GET /classes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubOwner {
    #[serde(default, alias = "canvasCourseId")]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    /// Absolute folder Mosaic uses for this owner, when the hub sends one.
    #[serde(default)]
    pub owner_folder: String,
    /// Relative folder under the files root (`Projects/Alpha`), when present.
    #[serde(default)]
    pub local_folder: String,
}

impl HubOwner {
    pub fn label(&self) -> &str {
        let display = self.display_name.trim();
        if !display.is_empty() {
            display
        } else {
            self.name.trim()
        }
    }
}

/// One Context row in a hub tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTreeItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// `file`, `folder`, or another hub kind string.
    #[serde(default)]
    pub kind: String,
    /// `local` or `drive`.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub absolute_path: Option<String>,
    #[serde(default, alias = "webViewLink")]
    pub open_url: Option<String>,
    #[serde(default)]
    pub is_drive_shortcut: bool,
    #[serde(default, alias = "modifiedAt", alias = "modifiedTime")]
    pub modified: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

/// Named Context group and the items Mosaic listed in it, in API order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubGroup {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub items: Vec<HubTreeItem>,
}

/// Ungrouped Context items. Mosaic's header is usually "Loose items".
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubLoose {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub items: Vec<HubTreeItem>,
}

/// `GET /tree?ownerType=&ownerId=` payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubTree {
    #[serde(default)]
    pub owner_type: String,
    #[serde(default)]
    pub owner_id: String,
    #[serde(default)]
    pub owner_folder: String,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub groups: Vec<HubGroup>,
    #[serde(default, deserialize_with = "deserialize_loose")]
    pub loose: HubLoose,
}

/// HTTP client with an in-memory cache. Safe to share across listing threads.
pub struct HubClient {
    app_url: String,
    token: String,
    agent: ureq::Agent,
    cache: Mutex<HubCache>,
}

struct HubCache {
    projects: Option<(Instant, Vec<HubOwner>)>,
    classes: Option<(Instant, Vec<HubOwner>)>,
    trees: HashMap<(OwnerType, String), HubTree>,
}

impl HubClient {
    /// `app_url` empty uses [`DEFAULT_APP_URL`]. A trailing slash is ignored.
    pub fn new(app_url: impl Into<String>, token: impl Into<String>) -> Self {
        let app_url = normalize_app_url(&app_url.into());
        let token = token.into().trim().to_string();
        Self {
            agent: agent_for(&app_url),
            app_url,
            token,
            cache: Mutex::new(HubCache {
                projects: None,
                classes: None,
                trees: HashMap::new(),
            }),
        }
    }

    /// URL and token from `MOSAIC_APP_URL` and `MOSAIC_LOCAL_API_TOKEN`.
    pub fn from_env() -> Self {
        let url = std::env::var("MOSAIC_APP_URL").unwrap_or_default();
        let token = std::env::var("MOSAIC_LOCAL_API_TOKEN").unwrap_or_default();
        Self::new(url, token)
    }

    pub fn app_url(&self) -> &str {
        &self.app_url
    }

    pub fn has_token(&self) -> bool {
        !self.token.is_empty()
    }

    /// Drop every cached list and tree. The next call talks to Mosaic again.
    pub fn invalidate(&self) {
        let mut cache = self.cache.lock();
        cache.projects = None;
        cache.classes = None;
        cache.trees.clear();
    }

    pub fn projects(&self) -> Result<Vec<HubOwner>, HubError> {
        self.cached_list(true)
    }

    pub fn classes(&self) -> Result<Vec<HubOwner>, HubError> {
        self.cached_list(false)
    }

    /// Project or class that owns `path`, using the cached owner lists.
    pub fn resolve_owner(
        &self,
        path: &std::path::Path,
        files_root: &std::path::Path,
    ) -> Result<Option<crate::merge::ResolvedOwner>, HubError> {
        let projects = self.projects()?;
        let classes = self.classes()?;
        Ok(crate::merge::resolve_owner(path, files_root, &projects, &classes))
    }

    /// Cached tree when one is stored and `refresh` is false.
    pub fn tree(&self, owner_type: OwnerType, owner_id: &str, refresh: bool) -> Result<HubTree, HubError> {
        let owner_id = owner_id.trim();
        if owner_id.is_empty() {
            return Err(HubError::Http { status: 400, message: "ownerId required".into() });
        }
        let key = (owner_type, owner_id.to_string());
        if !refresh {
            if let Some(tree) = self.cache.lock().trees.get(&key).cloned() {
                return Ok(tree);
            }
        }
        let path = format!(
            "/api/local-hub/tree?ownerType={}&ownerId={}",
            owner_type.as_str(),
            encode_query(owner_id)
        );
        let tree: HubTree = self.get_json(&path)?;
        let mut cache = self.cache.lock();
        if let Some(prev) = cache.trees.get(&key) {
            if !tree.generated_at.is_empty() && prev.generated_at == tree.generated_at {
                return Ok(prev.clone());
            }
        }
        cache.trees.insert(key, tree.clone());
        Ok(tree)
    }

    fn cached_list(&self, projects: bool) -> Result<Vec<HubOwner>, HubError> {
        {
            let cache = self.cache.lock();
            let slot = if projects { &cache.projects } else { &cache.classes };
            if let Some((at, list)) = slot {
                if at.elapsed() < LIST_TTL {
                    return Ok(list.clone());
                }
            }
        }
        let path = if projects { "/api/local-hub/projects" } else { "/api/local-hub/classes" };
        let key = if projects { "projects" } else { "classes" };
        let body = self.get_text(path)?;
        let list = parse_owner_list(&body, key)?;
        let mut cache = self.cache.lock();
        let slot = if projects { &mut cache.projects } else { &mut cache.classes };
        *slot = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, HubError> {
        let body = self.get_text(path)?;
        serde_json::from_str(&body).map_err(|e| HubError::Decode(e.to_string()))
    }

    fn get_text(&self, path: &str) -> Result<String, HubError> {
        let url = format!("{}{path}", self.app_url);
        let mut req = self.agent.get(&url);
        if !self.token.is_empty() {
            req = req.header("Authorization", format!("Bearer {}", self.token));
        }
        let resp = req.call().map_err(|_| HubError::Unavailable)?;
        let status = resp.status().as_u16();
        let mut body = String::new();
        let read = resp.into_body().into_reader().take(BODY_MAX + 1).read_to_string(&mut body);
        if read.is_err() {
            return Err(HubError::Unavailable);
        }
        if body.len() as u64 > BODY_MAX {
            return Err(HubError::Decode("response larger than 8 MB".into()));
        }
        match status {
            200 => Ok(body),
            401 => Err(HubError::Unauthorized),
            503 => Err(HubError::Unavailable),
            other => Err(HubError::Http { status: other, message: short_error_body(&body) }),
        }
    }
}

pub fn parse_tree(raw: &str) -> Result<HubTree, HubError> {
    serde_json::from_str(raw).map_err(|e| HubError::Decode(e.to_string()))
}

pub fn parse_projects(raw: &str) -> Result<Vec<HubOwner>, HubError> {
    parse_owner_list(raw, "projects")
}

pub fn parse_classes(raw: &str) -> Result<Vec<HubOwner>, HubError> {
    parse_owner_list(raw, "classes")
}

fn parse_owner_list(raw: &str, key: &str) -> Result<Vec<HubOwner>, HubError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| HubError::Decode(e.to_string()))?;
    let array = if let Some(arr) = value.as_array() {
        arr.clone()
    } else if let Some(arr) = value.get(key).and_then(|v| v.as_array()) {
        arr.clone()
    } else {
        return Err(HubError::Decode(format!("expected a JSON array or {{\"{key}\": [...]}}")));
    };
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let owner: HubOwner = serde_json::from_value(item).map_err(|e| HubError::Decode(e.to_string()))?;
        if owner.id.is_empty() {
            continue;
        }
        out.push(owner);
    }
    Ok(out)
}

fn deserialize_loose<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<HubLoose, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(HubLoose::default()),
        Some(serde_json::Value::Array(items)) => {
            let items = serde_json::from_value(serde_json::Value::Array(items)).map_err(serde::de::Error::custom)?;
            Ok(HubLoose { name: "Loose items".into(), items })
        }
        Some(other) => serde_json::from_value(other).map_err(serde::de::Error::custom),
    }
}

fn normalize_app_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_APP_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

fn agent_for(app_url: &str) -> ureq::Agent {
    let mut config = ureq::Agent::config_builder()
        .https_only(app_url.starts_with("https://"))
        .timeout_connect(Some(HTTP_TIMEOUT))
        .timeout_recv_body(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build());
    // Local Mosaic is on this machine; a system proxy would send the token off-box.
    if !is_loopback_url(app_url) {
        if let Some(proxy) = ureq::Proxy::try_from_env() {
            config = config.proxy(Some(proxy));
        }
    }
    config.build().into()
}

fn is_loopback_url(url: &str) -> bool {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host).trim_matches(|c| c == '[' || c == ']');
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn encode_query(raw: &str) -> String {
    let mut out = String::new();
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn short_error_body(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
            return err.to_string();
        }
    }
    trimmed.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    const TREE: &str = include_str!("../tests/fixtures/hub_tree.json");
    const TREE_REFRESHED: &str = include_str!("../tests/fixtures/hub_tree_refreshed.json");
    const PROJECTS: &str = include_str!("../tests/fixtures/hub_projects.json");
    const CLASSES: &str = include_str!("../tests/fixtures/hub_classes.json");

    #[test]
    fn tree_fixture_reads_groups_loose_and_drive_shortcut() {
        let tree = parse_tree(TREE).unwrap();
        assert_eq!(tree.owner_type, "project");
        assert_eq!(tree.owner_id, "p-alpha");
        assert_eq!(tree.owner_folder, r"C:\Users\me\Documents\Mosaic\Projects\Alpha");
        assert_eq!(tree.generated_at, "2026-12-26T10:00:00.000Z");
        assert_eq!(tree.groups.len(), 1);
        assert_eq!(tree.groups[0].name, "Work");
        assert_eq!(tree.groups[0].items[0].name, "notes.md");
        assert_eq!(tree.groups[0].items[0].absolute_path.as_deref(), Some(r"C:\Users\me\Documents\Mosaic\Projects\Alpha\notes.md"));
        let sheet = &tree.groups[0].items[1];
        assert!(sheet.is_drive_shortcut);
        assert_eq!(sheet.source, "drive");
        assert!(sheet.absolute_path.is_none());
        assert_eq!(sheet.open_url.as_deref(), Some("https://docs.google.com/spreadsheets/d/sheet-1"));
        assert_eq!(tree.loose.name, "Loose items");
        assert_eq!(tree.loose.items[0].name, "loose.txt");
    }

    #[test]
    fn tree_fixture_tolerates_missing_fields_and_array_loose() {
        let tree = parse_tree(r#"{"ownerType":"class","ownerId":"101","generatedAt":"t","loose":[{"id":"a","name":"hw.pdf"}]}"#).unwrap();
        assert!(tree.groups.is_empty());
        assert_eq!(tree.loose.name, "Loose items");
        assert_eq!(tree.loose.items[0].id, "a");
        assert!(!tree.loose.items[0].is_drive_shortcut);
    }

    #[test]
    fn project_and_class_list_fixtures() {
        let projects = parse_projects(PROJECTS).unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].id, "p-alpha");
        assert_eq!(projects[0].label(), "Alpha");
        assert_eq!(projects[0].owner_folder, r"C:\Users\me\Documents\Mosaic\Projects\Alpha");
        assert_eq!(projects[1].local_folder, "Projects/Beta");

        let classes = parse_classes(CLASSES).unwrap();
        assert_eq!(classes.len(), 1);
        assert_eq!(classes[0].id, "101");
        assert_eq!(classes[0].label(), "CS101");
        assert_eq!(classes[0].owner_folder, r"C:\Users\me\Documents\Mosaic\Classes\CS101");
    }

    #[test]
    fn list_parser_accepts_a_bare_array_and_skips_rows_without_id() {
        let list = parse_projects(r#"[{"id":"p1","name":"One"},{"name":"no-id"}]"#).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "p1");
    }

    #[test]
    fn client_reads_tree_and_sends_bearer_token() {
        let mock = MockHub::start();
        mock.set_route("/api/local-hub/tree", 200, TREE);
        let client = HubClient::new(mock.url(), "secret-token");
        let tree = client.tree(OwnerType::Project, "p-alpha", false).unwrap();
        assert_eq!(tree.groups[0].items.len(), 2);
        assert_eq!(mock.last_auth().as_deref(), Some("Bearer secret-token"));
        assert!(mock.last_path().contains("ownerType=project"));
        assert!(mock.last_path().contains("ownerId=p-alpha"));
    }

    #[test]
    fn tree_and_list_use_the_memory_cache() {
        let mock = MockHub::start();
        mock.set_route("/api/local-hub/tree", 200, TREE);
        mock.set_route("/api/local-hub/projects", 200, PROJECTS);
        let client = HubClient::new(mock.url(), "t");
        let first = client.tree(OwnerType::Project, "p-alpha", false).unwrap();
        let second = client.tree(OwnerType::Project, "p-alpha", false).unwrap();
        assert_eq!(first, second);
        assert_eq!(mock.hits("/api/local-hub/tree"), 1);

        let projects = client.projects().unwrap();
        let again = client.projects().unwrap();
        assert_eq!(projects, again);
        assert_eq!(mock.hits("/api/local-hub/projects"), 1);
    }

    #[test]
    fn refresh_keeps_the_cached_tree_when_generated_at_is_unchanged() {
        let mock = MockHub::start();
        mock.set_route("/api/local-hub/tree", 200, TREE);
        let client = HubClient::new(mock.url(), "t");
        client.tree(OwnerType::Project, "p-alpha", false).unwrap();
        mock.set_route("/api/local-hub/tree", 200, TREE);
        let same = client.tree(OwnerType::Project, "p-alpha", true).unwrap();
        assert_eq!(same.generated_at, "2026-12-26T10:00:00.000Z");
        assert_eq!(mock.hits("/api/local-hub/tree"), 2);

        mock.set_route("/api/local-hub/tree", 200, TREE_REFRESHED);
        let next = client.tree(OwnerType::Project, "p-alpha", true).unwrap();
        assert_eq!(next.generated_at, "2026-12-26T11:00:00.000Z");
        assert_eq!(next.groups[0].items[0].name, "notes-v2.md");
    }

    #[test]
    fn unauthorized_and_unavailable_map_to_hub_errors() {
        let mock = MockHub::start();
        mock.set_route("/api/local-hub/tree", 401, r#"{"error":"Unauthorized"}"#);
        let client = HubClient::new(mock.url(), "wrong");
        assert_eq!(client.tree(OwnerType::Class, "101", false), Err(HubError::Unauthorized));

        mock.set_route("/api/local-hub/projects", 503, r#"{"error":"Local files are only available in laptop offline mode"}"#);
        assert_eq!(client.projects(), Err(HubError::Unavailable));
    }

    #[test]
    fn connect_failure_is_unavailable() {
        let client = HubClient::new("http://127.0.0.1:1", "t");
        assert_eq!(client.classes(), Err(HubError::Unavailable));
    }

    #[test]
    fn from_env_defaults_to_localhost() {
        // Other tests do not set these; empty means the documented defaults.
        let client = HubClient::new("", "");
        assert_eq!(client.app_url(), DEFAULT_APP_URL);
        assert!(!client.has_token());
    }

    #[test]
    fn client_resolves_owner_from_cached_lists() {
        let mock = MockHub::start();
        mock.set_route("/api/local-hub/projects", 200, PROJECTS);
        mock.set_route("/api/local-hub/classes", 200, CLASSES);
        let client = HubClient::new(mock.url(), "t");
        let root = std::path::Path::new(r"C:\Users\me\Documents\Mosaic");
        let alpha = std::path::Path::new(r"C:\Users\me\Documents\Mosaic\Projects\Alpha");
        let owner = client.resolve_owner(alpha, root).unwrap().unwrap();
        assert_eq!(owner.owner_id, "p-alpha");
        assert!(crate::merge::is_owner_root(alpha, &owner));
        let class = std::path::Path::new(r"C:\Users\me\Documents\Mosaic\Classes\CS101");
        let class_owner = client.resolve_owner(class, root).unwrap().unwrap();
        assert_eq!(class_owner.owner_id, "101");
        assert_eq!(mock.hits("/api/local-hub/projects"), 1);
        assert_eq!(mock.hits("/api/local-hub/classes"), 1);
        let again = client.resolve_owner(alpha, root).unwrap().unwrap();
        assert_eq!(again.owner_id, "p-alpha");
        assert_eq!(mock.hits("/api/local-hub/projects"), 1);
    }

    struct MockHub {
        url: String,
        hits: Arc<Mutex<HashMap<String, usize>>>,
        last_auth: Arc<Mutex<Option<String>>>,
        last_path: Arc<Mutex<String>>,
        routes: Arc<Mutex<HashMap<String, (u16, String)>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl MockHub {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(Mutex::new(HashMap::new()));
            let last_auth = Arc::new(Mutex::new(None));
            let last_path = Arc::new(Mutex::new(String::new()));
            let routes = Arc::new(Mutex::new(HashMap::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let thread = {
                let hits = hits.clone();
                let last_auth = last_auth.clone();
                let last_path = last_path.clone();
                let routes = routes.clone();
                let stop = stop.clone();
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => handle_client(stream, &hits, &last_auth, &last_path, &routes),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self { url, hits, last_auth, last_path, routes, stop, thread: Some(thread) }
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
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn handle_client(
        mut stream: TcpStream,
        hits: &Mutex<HashMap<String, usize>>,
        last_auth: &Mutex<Option<String>>,
        last_path: &Mutex<String>,
        routes: &Mutex<HashMap<String, (u16, String)>>,
    ) {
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
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("authorization:") {
                auth = Some(value.trim().to_string());
                // Restore original header value (Bearer ...) from the raw line.
                if let Some((_, raw)) = line.split_once(':') {
                    auth = Some(raw.trim().to_string());
                }
            }
        }
        *last_auth.lock().unwrap() = auth;
        *last_path.lock().unwrap() = path;
        *hits.lock().unwrap().entry(path_only.clone()).or_insert(0) += 1;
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
