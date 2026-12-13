use crate::resource_rules::{Method, Rule, RuleStore, Target, read_file};
use aes::Aes192;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use reqwest::header::{ACCEPT, IF_MODIFIED_SINCE, LAST_MODIFIED};
use ruffle_core::backend::navigator::{ErrorResponse, NavigationMethod, OwnedFuture, Request};
use ruffle_core::loader::Error;
use ruffle_frontend_utils::backends::navigator::{
    InterceptedResponse, RequestInterceptor, spawn_tokio,
};
use scrypt::{Params as ScryptParams, scrypt};
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Display;
use std::fs::{self, FileTimes, OpenOptions};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::{Host, Url};

const SEER2_PATH: &str = "/seer2";
const BLOOM_PATH: &str = "/config/bloom-path.data";
const VERSION_CONTROL_PREFIX: &str = "/version/seer2-next-client/v";
pub const SEER2_RELEASES_URL: &str =
    "https://github.com/arcadia-star/seer2-next-client-rs/releases";
const MAGIC_PATH: &str = "/seer2-next-client-hello";
const FLASH_POLICY_PATH: &str = "/crossdomain.xml";
const ROOT_DNS: &str = "next-client-root.733702.xyz";
const DOH_JSON_ENDPOINTS: [&str; 3] = [
    "https://223.5.5.5/resolve?name=next-client-root.733702.xyz&type=A",
    "https://223.6.6.6/resolve?name=next-client-root.733702.xyz&type=A",
    "https://1.1.1.1/dns-query?name=next-client-root.733702.xyz&type=A",
];
const DOH_TIMEOUT: Duration = Duration::from_secs(5);
const LEGACY_UPSTREAM: &str = "http://seer2.61.com/";
const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
const CACHE_PRUNE_INTERVAL_WRITES: usize = 64;
const MAX_NETWORK_RECORDS: usize = 2_000;
const MAX_DERIVED_CACHE_KEYS: usize = 1_024;
const FLASH_POLICY_DATA: &str = concat!(
    r#"<?xml version="1.0"?>"#,
    r#"<!DOCTYPE cross-domain-policy SYSTEM "#,
    r#""http://www.macromedia.com/xml/dtds/cross-domain-policy.dtd">"#,
    r#"<cross-domain-policy><allow-access-from domain="*" /></cross-domain-policy>"#
);

type Aes192CbcEncryptor = cbc::Encryptor<Aes192>;
type Aes192CbcDecryptor = cbc::Decryptor<Aes192>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkRequestSource {
    Pending,
    Internal,
    Override,
    FileRule,
    Rewrite,
    Cache,
    VersionedUpstream,
    LegacyUpstream,
    Error,
}

impl NetworkRequestSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Internal => "Internal",
            Self::Override => "Override",
            Self::FileRule => "FileRule",
            Self::Rewrite => "Rewrite",
            Self::Cache => "Cache",
            Self::VersionedUpstream => "Versioned",
            Self::LegacyUpstream => "Legacy",
            Self::Error => "Error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NetworkRequestRecord {
    pub id: u64,
    pub started_at_millis: u128,
    pub duration_millis: Option<u128>,
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    pub source: NetworkRequestSource,
    pub request: Option<Arc<HttpPreview>>,
    pub response: Option<Arc<HttpPreview>>,
    pub response_bytes: Option<usize>,
    pub upstream_url: Option<String>,
    pub error: Option<String>,
}

/// Cumulative Seer2 cache metrics, matching seer2-next-client's
/// `CacheMetricKey` counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Seer2CacheMetrics {
    pub hit: u64,
    pub cached: u64,
    pub expired: u64,
    pub checked: u64,
    pub unchanged: u64,
    pub changed: u64,
    pub proxy: u64,
    pub fetch: u64,
}

#[derive(Default)]
struct CacheMetricCounters {
    hit: AtomicU64,
    cached: AtomicU64,
    expired: AtomicU64,
    checked: AtomicU64,
    unchanged: AtomicU64,
    changed: AtomicU64,
    proxy: AtomicU64,
    fetch: AtomicU64,
}

impl CacheMetricCounters {
    fn snapshot(&self) -> Seer2CacheMetrics {
        Seer2CacheMetrics {
            hit: self.hit.load(Ordering::Relaxed),
            cached: self.cached.load(Ordering::Relaxed),
            expired: self.expired.load(Ordering::Relaxed),
            checked: self.checked.load(Ordering::Relaxed),
            unchanged: self.unchanged.load(Ordering::Relaxed),
            changed: self.changed.load(Ordering::Relaxed),
            proxy: self.proxy.load(Ordering::Relaxed),
            fetch: self.fetch.load(Ordering::Relaxed),
        }
    }

    fn report(&self, key: CacheMetricKey) {
        let counter = match key {
            CacheMetricKey::Hit => &self.hit,
            CacheMetricKey::Cached => &self.cached,
            CacheMetricKey::Expired => &self.expired,
            CacheMetricKey::Checked => &self.checked,
            CacheMetricKey::Unchanged => &self.unchanged,
            CacheMetricKey::Changed => &self.changed,
            CacheMetricKey::Proxy => &self.proxy,
            CacheMetricKey::Fetch => &self.fetch,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
enum CacheMetricKey {
    Hit,
    Cached,
    Expired,
    Checked,
    Unchanged,
    Changed,
    Proxy,
    Fetch,
}

fn cache_metric_counters() -> &'static CacheMetricCounters {
    static METRICS: OnceLock<CacheMetricCounters> = OnceLock::new();
    METRICS.get_or_init(CacheMetricCounters::default)
}

fn report_cache_metric(key: CacheMetricKey) {
    cache_metric_counters().report(key);
}

pub fn seer2_cache_metrics() -> Seer2CacheMetrics {
    cache_metric_counters().snapshot()
}

static RUNTIME_CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Clear the volatile request/runtime cache. Reqwest does not maintain a
/// Chromium-style response cache, so the native equivalent is to invalidate
/// the cached version root and Bloom manifest.
pub fn reset_seer2_version_manifest() {
    RUNTIME_CACHE_GENERATION.fetch_add(1, Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Seer2FileCacheClearResult {
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub failed_files: usize,
}

/// Delete only files that match the Electron-compatible encrypted game-cache
/// naming scheme, preserving unrelated files in the directory.
pub fn clear_seer2_file_cache(directory: &Path) -> io::Result<Seer2FileCacheClearResult> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error),
    };
    let mut result = Seer2FileCacheClearResult::default();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                result.failed_files += 1;
                tracing::warn!("Unable to inspect a Seer2 cache entry while clearing: {error}");
                continue;
            }
        };
        if !is_cache_file_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let bytes = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        match fs::remove_file(entry.path()) {
            Ok(()) => {
                result.removed_files += 1;
                result.removed_bytes = result.removed_bytes.saturating_add(bytes);
            }
            Err(error) => {
                result.failed_files += 1;
                tracing::warn!(
                    "Unable to remove Seer2 cache file {}: {error}",
                    entry.path().display()
                );
            }
        }
    }
    Ok(result)
}

const PREVIEW_BUDGET: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct HttpPreview {
    pub headers: String,
    pub body: Vec<u8>,
    pub len: usize,
    pub binary: bool,
}

impl HttpPreview {
    fn capture(headers: String, body: &[u8]) -> Self {
        let binary = body
            .iter()
            .take(512)
            .any(|&b| b < 9 || (14..32).contains(&b))
            || matches!(body.get(..3), Some(b"FWS" | b"CWS" | b"ZWS"));
        let limit = if binary { 4096 } else { 65536 };
        Self {
            headers,
            body: body[..body.len().min(limit)].to_vec(),
            len: body.len(),
            binary,
        }
    }

    fn request(headers: &[(String, String)], body: Option<&(Vec<u8>, String)>) -> Self {
        let mut lines = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect::<Vec<_>>();
        if let Some((_, mime)) = body
            && !lines
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            lines.push(("Content-Type", mime));
        }
        Self::capture(
            header_text(lines),
            body.map_or(&[], |(data, _)| data.as_slice()),
        )
    }

    fn size(&self) -> usize {
        self.headers.len() + self.body.len()
    }
}

fn header_text<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut lines = String::new();
    for (name, value) in headers {
        let key = name.to_ascii_lowercase();
        let value = if [
            "authorization",
            "cookie",
            "token",
            "api-key",
            "apikey",
            "secret",
            "password",
        ]
        .iter()
        .any(|name| key.contains(name))
        {
            "[redacted]"
        } else {
            value
        };
        if lines.len() + name.len() + value.len() > 16384 {
            lines.push('…');
            break;
        }
        lines.push_str(name);
        lines.push_str(": ");
        lines.push_str(value);
        lines.push('\n');
    }
    lines
}

fn response_headers(response: &reqwest::Response) -> String {
    header_text(
        response
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str(), v.to_str().unwrap_or("[binary]"))),
    )
}

impl NetworkRequestRecord {
    fn preview_size(&self) -> usize {
        self.request.as_ref().map_or(0, |p| p.size())
            + self.response.as_ref().map_or(0, |p| p.size())
    }
}

impl NetworkMonitorState {
    // Drop old payloads before the list entries. Keep URLs and timings searchable.
    fn trim_previews(&mut self) {
        if self.preview_bytes <= PREVIEW_BUDGET {
            return;
        }
        for entry in &mut self.records {
            let size = entry.preview_size();
            if size > 0 {
                self.preview_bytes = self.preview_bytes.saturating_sub(size);
                let record = Arc::make_mut(entry);
                record.request = None;
                record.response = None;
                if self.preview_bytes <= PREVIEW_BUDGET {
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
struct NetworkMonitorState {
    next_id: u64,
    records: VecDeque<Arc<NetworkRequestRecord>>,
    preview_bytes: usize,
}

#[derive(Default)]
pub struct NetworkMonitor {
    state: Mutex<NetworkMonitorState>,
}

impl NetworkMonitor {
    fn begin(&self, method: String, url: String, request: HttpPreview) -> u64 {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        if state.records.len() == MAX_NETWORK_RECORDS
            && let Some(old) = state.records.pop_front()
        {
            state.preview_bytes = state.preview_bytes.saturating_sub(old.preview_size());
        }
        state.preview_bytes += request.size();
        state.records.push_back(Arc::new(NetworkRequestRecord {
            request: Some(Arc::new(request)),
            response: None,
            id,
            started_at_millis: system_time_millis(SystemTime::now()),
            duration_millis: None,
            method,
            url,
            status: None,
            source: NetworkRequestSource::Pending,
            response_bytes: None,
            upstream_url: None,
            error: None,
        }));
        state.trim_previews();
        id
    }

    fn finish(&self, id: u64, duration_millis: u128, result: Result<&Seer2Response, &String>) {
        let preview = result.ok().map(|res| {
            Arc::new(HttpPreview::capture(
                res.headers.clone(),
                &res.response.body,
            ))
        });
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(entry) = state.records.iter_mut().rev().find(|entry| entry.id == id) else {
            return;
        };
        let record = Arc::make_mut(entry);
        record.duration_millis = Some(duration_millis);
        match result {
            Ok(res) => {
                record.status = Some(res.response.status);
                record.source = res.source;
                record.response_bytes = Some(res.response.body.len());
                record.upstream_url.clone_from(&res.upstream_url);
                record.response = preview;
                state.preview_bytes += record.response.as_ref().map_or(0, |p| p.size());
                state.trim_previews();
            }
            Err(err) => {
                record.source = NetworkRequestSource::Error;
                record.error = Some(err.clone());
            }
        }
    }

    pub fn snapshot(&self) -> Vec<Arc<NetworkRequestRecord>> {
        self.state
            .lock()
            .map(|state| state.records.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.records.clear();
            state.preview_bytes = 0;
        }
    }
}

pub fn seer2_network_monitor() -> &'static NetworkMonitor {
    static MONITOR: OnceLock<NetworkMonitor> = OnceLock::new();
    MONITOR.get_or_init(NetworkMonitor::default)
}

struct Seer2Response {
    headers: String,
    response: InterceptedResponse,
    source: NetworkRequestSource,
    upstream_url: Option<String>,
}

/// In-process equivalent of the Electron Seer2 HTTP interceptor.
///
/// Requests keep their original HTTP URL, but matching resources are served
/// from an override directory, the compatible encrypted cache, or an upstream
/// server. No TCP listener is created.
#[derive(Clone)]
pub struct Seer2VirtualHttp {
    virtual_host: bool,
    rules: Option<RuleStore>,
    rewrite_client: Arc<OnceLock<reqwest::Client>>,
    local_login_server: bool,
    proxy_root: Arc<Mutex<Option<PathBuf>>>,
    cache_directory: PathBuf,
    legacy_upstream: Url,
    runtime: Arc<Mutex<RuntimeCache>>,
    file_locks: Arc<Mutex<HashSet<String>>>,
    initial_cache_maintenance: Arc<tokio::sync::OnceCell<()>>,
    cache_writes: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct Runtime {
    root_url: Url,
    bloom: BloomFilter,
}

struct RuntimeCache {
    generation: u64,
    value: Option<Runtime>,
}

#[derive(Clone)]
struct BloomFilter {
    function_count: usize,
    bits: Vec<u8>,
}

impl Seer2VirtualHttp {
    pub fn new(
        initial_url: &Url,
        cache_directory: PathBuf,
        proxy_root: Option<PathBuf>,
    ) -> Result<Self, String> {
        if initial_url.scheme() != "http" || !is_virtual_host(initial_url) {
            return Err(
                "Seer2 virtual HTTP requires a loopback or seer2.client HTTP movie URL".to_string(),
            );
        }

        Self::create(initial_url, cache_directory, proxy_root, true)
    }

    pub fn rules_only(
        initial_url: &Url,
        cache_directory: PathBuf,
        rules: RuleStore,
    ) -> Result<Self, String> {
        let mut server = Self::create(initial_url, cache_directory, None, false)?;
        server.set_rules(rules);
        Ok(server)
    }

    fn create(
        initial_url: &Url,
        cache_directory: PathBuf,
        proxy_root: Option<PathBuf>,
        virtual_host: bool,
    ) -> Result<Self, String> {
        seer2_network_monitor().clear();

        Ok(Self {
            virtual_host,
            rules: None,
            rewrite_client: Arc::new(OnceLock::new()),
            // Keep this flag for the movie session: configuration requests do
            // not necessarily carry the query parameters from the initial SWF.
            local_login_server: initial_url
                .query_pairs()
                .any(|(key, value)| key == "local" && value == "ture"),
            proxy_root: Arc::new(Mutex::new(proxy_root)),
            cache_directory,
            legacy_upstream: Url::parse(LEGACY_UPSTREAM).map_err(|error| error.to_string())?,
            runtime: Arc::new(Mutex::new(RuntimeCache {
                generation: RUNTIME_CACHE_GENERATION.load(Ordering::SeqCst),
                value: None,
            })),
            file_locks: Arc::new(Mutex::new(HashSet::new())),
            initial_cache_maintenance: Arc::new(tokio::sync::OnceCell::new()),
            cache_writes: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn set_rules(&mut self, rules: RuleStore) {
        self.rules = Some(rules);
    }

    fn handles(&self, url: &Url) -> bool {
        self.virtual_host && url.scheme() == "http" && is_virtual_host(url)
    }

    /// Update the override directory for future requests without restarting the movie.
    pub fn set_proxy_root(&self, proxy_root: Option<PathBuf>) {
        *self
            .proxy_root
            .lock()
            .expect("Seer2 proxy root lock poisoned") = proxy_root;
    }

    fn matching_rule(&self, url: &Url, method: NavigationMethod) -> Option<Rule> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let method = match method {
            NavigationMethod::Get => Method::Get,
            NavigationMethod::Post => Method::Post,
        };
        self.rules.as_ref()?.find(url, method)
    }

    #[cfg(test)]
    async fn handle(
        &self,
        url: Url,
        method: NavigationMethod,
        body: Option<(Vec<u8>, String)>,
        headers: Vec<(String, String)>,
        client: Option<reqwest::Client>,
    ) -> Result<Seer2Response, String> {
        let rule = self.matching_rule(&url, method);
        self.dispatch(url, method, body, headers, client, rule)
            .await
    }

    async fn dispatch(
        &self,
        url: Url,
        method: NavigationMethod,
        request_body: Option<(Vec<u8>, String)>,
        request_headers: Vec<(String, String)>,
        client: Option<reqwest::Client>,
        selected: Option<Rule>,
    ) -> Result<Seer2Response, String> {
        let original_url = url.to_string();
        let url_path = url.path().to_string();
        tracing::debug!("Seer2 virtual HTTP {method} {original_url}");

        if self.handles(&url) {
            if self.local_login_server
                && method == NavigationMethod::Get
                && matches!(
                    url_path.as_str(),
                    "/seer2/config/ip/cncsr2login.61.com"
                        | "/seer2/config/ip/sr2login.61.com"
                        | "/seer2/config/ip/ctsr2login.61.com"
                )
            {
                tracing::info!("Seer2 local login server override: {url_path} -> 127.0.0.1:5001");
                return Ok(response(
                    original_url,
                    200,
                    b"127.0.0.1:5001".to_vec(),
                    NetworkRequestSource::Internal,
                    None,
                ));
            }

            if url_path == MAGIC_PATH {
                let body = format!(r#"{{"version":"{}"}}"#, env!("CARGO_PKG_VERSION")).into_bytes();
                return Ok(response(
                    original_url,
                    200,
                    body,
                    NetworkRequestSource::Internal,
                    None,
                ));
            }

            if url_path == FLASH_POLICY_PATH {
                return Ok(response(
                    original_url,
                    200,
                    FLASH_POLICY_DATA.as_bytes().to_vec(),
                    NetworkRequestSource::Internal,
                    None,
                ));
            }
        }
        if selected.is_none()
            && (!self.handles(&url)
                || url_path.ends_with('/')
                || url_path.ends_with('\\')
                || !url_path.starts_with("/seer2/"))
        {
            return Ok(response(
                original_url,
                403,
                b"not a valid path".to_vec(),
                NetworkRequestSource::Internal,
                None,
            ));
        }

        if !(self.handles(&url) && url_path.strip_prefix(SEER2_PATH) == Some(BLOOM_PATH))
            && let Some(mut rule) = selected
        {
            let template = rule.target.clone();
            rule.target = rule.expand(&url).map_err(|e| e.to_string())?;
            let target = rule.destination().map_err(|e| e.to_string())?;
            let result = match target {
                Target::File(path) => {
                    let bytes = tokio::task::spawn_blocking(move || read_file(&path, &template))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| format!("FileRule {} — {e}", rule.target))?;
                    report_cache_metric(CacheMetricKey::Proxy);
                    response(
                        original_url,
                        200,
                        bytes,
                        NetworkRequestSource::FileRule,
                        Some(rule.target),
                    )
                }
                Target::Game(dest) => {
                    // Resolve once, using only the destination's proxy and cache key.
                    let mut result = self
                        .resource(dest, NavigationMethod::Get, None, Vec::new(), client)
                        .await
                        .map_err(|e| format!("Rewrite {} — {e}", rule.target))?;
                    result.response.url = original_url;
                    result.source = NetworkRequestSource::Rewrite;
                    result.upstream_url = Some(rule.target);
                    result
                }
                Target::Remote(dest) => {
                    // A separate client keeps game cookies, headers and the original
                    // query out of the replacement request and bypasses the game cache.
                    if self.rewrite_client.get().is_none() {
                        let http = reqwest::Client::builder()
                            .timeout(Duration::from_secs(20))
                            .build()
                            .map_err(|e| e.to_string())?;
                        let _ = self.rewrite_client.set(http);
                    }
                    let http = self
                        .rewrite_client
                        .get()
                        .expect("initialized rewrite client");
                    // Never relay form data to a different origin.
                    let builder =
                        if method == NavigationMethod::Post && url.origin() == dest.origin() {
                            build_upstream_request(http, dest, method, request_body, vec![])
                        } else {
                            http.get(dest)
                        };
                    let remote = builder
                        .send()
                        .await
                        .map_err(|e| format!("Rewrite {} — {e}", rule.target))?;
                    let status = remote.status().as_u16();
                    let headers = response_headers(&remote);
                    let bytes = remote
                        .bytes()
                        .await
                        .map_err(|e| format!("Rewrite {} — {e}", rule.target))?;
                    report_cache_metric(CacheMetricKey::Fetch);
                    Seer2Response {
                        headers,
                        ..response(
                            original_url,
                            status,
                            bytes.to_vec(),
                            NetworkRequestSource::Rewrite,
                            Some(rule.target),
                        )
                    }
                }
            };
            return Ok(result);
        }
        self.resource(url, method, request_body, request_headers, client)
            .await
    }

    async fn resource(
        &self,
        url: Url,
        method: NavigationMethod,
        request_body: Option<(Vec<u8>, String)>,
        request_headers: Vec<(String, String)>,
        client: Option<reqwest::Client>,
    ) -> Result<Seer2Response, String> {
        let original_url = url.to_string();
        let url_path = url.path().to_string();
        if method == NavigationMethod::Get
            && let Some(file_path) = self.proxy_file_path(&url_path)
            && file_path.is_file()
        {
            let read_path = file_path.clone();
            match tokio::task::spawn_blocking(move || fs::read(read_path)).await {
                Ok(Ok(body)) => {
                    tracing::info!("Seer2 virtual HTTP proxy file: {url_path}");
                    report_cache_metric(CacheMetricKey::Proxy);
                    return Ok(response(
                        original_url,
                        200,
                        body,
                        NetworkRequestSource::Override,
                        None,
                    ));
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        "Failed to read Seer2 proxy file {}: {error}",
                        file_path.display()
                    );
                }
                Err(error) => tracing::warn!(
                    "Failed to join Seer2 proxy file read for {}: {error}",
                    file_path.display()
                ),
            }
        }

        let bloom_path = url_path
            .strip_prefix(SEER2_PATH)
            .unwrap_or_default()
            .to_string();
        if bloom_path == BLOOM_PATH {
            return Ok(response(
                original_url,
                403,
                Vec::new(),
                NetworkRequestSource::Internal,
                None,
            ));
        }

        self.ensure_initial_cache_maintenance().await;

        let client =
            client.ok_or_else(|| "Network is unavailable for Seer2 virtual HTTP".to_string())?;
        let runtime = self.load_runtime(&client).await?;
        let path_hit_bloom = runtime.bloom.contains(&bloom_path);
        let cache_file = self.cache_file_path(&url_path);

        if method == NavigationMethod::Get
            && !self.is_file_locked(&bloom_path)
            && let Ok(metadata) = fs::metadata(&cache_file)
            && metadata.is_file()
        {
            let modified = metadata.modified().ok();
            let cache_is_current = if path_hit_bloom {
                modified.is_some_and(|modified| {
                    runtime
                        .bloom
                        .contains(&format!("{bloom_path}?v={}", system_time_millis(modified)))
                })
            } else {
                true
            };

            if cache_is_current {
                let read_key = bloom_path.clone();
                let read_path = cache_file.clone();
                match tokio::task::spawn_blocking(move || {
                    let body = read_with_decipher(&read_key, &read_path)?;
                    touch_cache_file(&read_path);
                    Ok::<_, io::Error>(body)
                })
                .await
                {
                    Ok(Ok(body)) => {
                        tracing::info!("Seer2 virtual HTTP cache hit: {url_path}");
                        report_cache_metric(CacheMetricKey::Hit);
                        if !path_hit_bloom && let Some(modified) = modified {
                            self.spawn_cache_check(
                                client.clone(),
                                bloom_path.clone(),
                                cache_file,
                                modified,
                            );
                        }
                        return Ok(response(
                            original_url,
                            200,
                            body,
                            NetworkRequestSource::Cache,
                            None,
                        ));
                    }
                    Ok(Err(error)) => tracing::warn!(
                        "Failed to read Seer2 cache file {}: {error}",
                        cache_file.display()
                    ),
                    Err(error) => tracing::warn!(
                        "Failed to join Seer2 cache read for {}: {error}",
                        cache_file.display()
                    ),
                }
            } else {
                tracing::info!("Seer2 virtual HTTP cache expired: {url_path}");
                report_cache_metric(CacheMetricKey::Expired);
            }
        }

        let (upstream_url, source) = if path_hit_bloom {
            (
                runtime.root_url.join(bloom_path.trim_start_matches('/')),
                NetworkRequestSource::VersionedUpstream,
            )
        } else {
            (
                self.legacy_upstream
                    .join(bloom_path.trim_start_matches('/')),
                NetworkRequestSource::LegacyUpstream,
            )
        };
        let mut upstream_url = upstream_url.map_err(|error| error.to_string())?;
        upstream_url.set_query(url.query());
        let upstream_url_string = upstream_url.to_string();

        tracing::info!("Seer2 virtual HTTP fetch: {original_url} -> {upstream_url}");
        report_cache_metric(CacheMetricKey::Fetch);
        let upstream_response =
            build_upstream_request(&client, upstream_url, method, request_body, request_headers)
                .send()
                .await
                .map_err(|error| error.to_string())?;
        let status = upstream_response.status().as_u16();
        let modified = response_modified_time(&upstream_response);
        let headers = response_headers(&upstream_response);
        let body = upstream_response
            .bytes()
            .await
            .map_err(|error| error.to_string())?
            .to_vec();

        if method == NavigationMethod::Get && status == 200 && self.lock_file(&bloom_path) {
            let server = self.clone();
            let cache_body = body.clone();
            let cache_key = bloom_path.clone();
            drop(tokio::task::spawn_blocking(move || {
                if let Err(error) =
                    server.store_cache_file(&cache_key, &cache_file, &cache_body, modified)
                {
                    tracing::warn!(
                        "Failed to write Seer2 cache file {}: {error}",
                        cache_file.display()
                    );
                }
                server.unlock_file(&cache_key);
            }));
        }

        Ok(Seer2Response {
            headers,
            ..response(
                original_url,
                status,
                body,
                source,
                Some(upstream_url_string),
            )
        })
    }

    async fn ensure_initial_cache_maintenance(&self) {
        let cache_directory = self.cache_directory.clone();
        self.initial_cache_maintenance
            .get_or_init(|| async move {
                match tokio::task::spawn_blocking(move || {
                    prune_cache_directory(&cache_directory, MAX_CACHE_BYTES)
                })
                .await
                {
                    Ok(Ok(result)) if result.removed_files > 0 => tracing::info!(
                        "Pruned {} Seer2 cache files ({} bytes); remaining size: {} bytes",
                        result.removed_files,
                        result.removed_bytes,
                        result.remaining_bytes
                    ),
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::warn!("Failed to prune Seer2 cache: {error}"),
                    Err(error) => {
                        tracing::warn!("Failed to join initial Seer2 cache maintenance: {error}")
                    }
                }
            })
            .await;
    }

    fn store_cache_file(
        &self,
        cache_key: &str,
        cache_file: &Path,
        body: &[u8],
        modified: Option<SystemTime>,
    ) -> io::Result<()> {
        write_with_cipher(cache_key, cache_file, body, modified)?;
        report_cache_metric(CacheMetricKey::Cached);
        let writes = self.cache_writes.fetch_add(1, Ordering::Relaxed) + 1;
        if writes.is_multiple_of(CACHE_PRUNE_INTERVAL_WRITES) {
            let result = prune_cache_directory(&self.cache_directory, MAX_CACHE_BYTES)?;
            if result.removed_files > 0 {
                tracing::info!(
                    "Pruned {} Seer2 cache files ({} bytes); remaining size: {} bytes",
                    result.removed_files,
                    result.removed_bytes,
                    result.remaining_bytes
                );
            }
        }
        Ok(())
    }

    async fn load_runtime(&self, client: &reqwest::Client) -> Result<Runtime, String> {
        let generation = RUNTIME_CACHE_GENERATION.load(Ordering::SeqCst);
        if let Some(runtime) = self.current_runtime(generation) {
            return Ok(runtime);
        }

        let mut system_ip: Option<IpAddr> = None;
        let mut system_error: Option<String> = None;

        match tokio::net::lookup_host((ROOT_DNS, 80)).await {
            Ok(addresses) => {
                let mut first = None;
                let mut first_v4 = None;
                for address in addresses {
                    let ip = address.ip();
                    first.get_or_insert(ip);
                    if ip.is_ipv4() {
                        first_v4 = Some(ip);
                        break;
                    }
                }
                if let Some(ip) = first_v4.or(first) {
                    if is_fake_or_unusable_root_ip(ip) {
                        tracing::info!(
                            "System DNS returned fake/reserved IP {ip} for {ROOT_DNS}; falling back to DoH"
                        );
                    } else {
                        system_ip = Some(ip);
                    }
                } else {
                    system_error = Some("Version root DNS returned no address".to_string());
                }
            }
            Err(error) => {
                system_error = Some(error.to_string());
            }
        }

        let runtime = if let Some(ip) = system_ip {
            match fetch_bloom_runtime(client, ip).await {
                Ok(runtime) => runtime,
                Err(RuntimeLoadError::VersionDisabled(err)) => return Err(err),
                Err(RuntimeLoadError::Network(err)) => {
                    tracing::warn!(
                        "Seer2 version manifest fetch via system DNS IP {ip} failed ({err}); retrying via DoH"
                    );
                    match resolve_root_ip_via_doh(client).await {
                        Ok(doh_ip) if doh_ip != ip => {
                            tracing::info!(
                                "Resolved {ROOT_DNS} via DoH to {doh_ip} (system DNS gave {ip})"
                            );
                            fetch_bloom_runtime(client, doh_ip)
                                .await
                                .map_err(RuntimeLoadError::into_message)?
                        }
                        Ok(_) => return Err(err),
                        Err(doh_err) => {
                            return Err(format!("{err} (DoH fallback failed: {doh_err})"));
                        }
                    }
                }
            }
        } else {
            let doh_ip = resolve_root_ip_via_doh(client).await.map_err(|doh_err| {
                if let Some(sys_err) = system_error {
                    format!("{sys_err} (DoH fallback failed: {doh_err})")
                } else {
                    format!("DoH resolution failed for {ROOT_DNS}: {doh_err}")
                }
            })?;
            tracing::info!("Resolved {ROOT_DNS} via DoH to {doh_ip}");
            fetch_bloom_runtime(client, doh_ip)
                .await
                .map_err(RuntimeLoadError::into_message)?
        };

        let mut state = self
            .runtime
            .lock()
            .map_err(|_| "Virtual HTTP runtime lock was poisoned".to_string())?;
        let stored = if state.generation == generation {
            state.value.get_or_insert_with(|| runtime.clone()).clone()
        } else {
            runtime
        };
        tracing::info!("Seer2 virtual HTTP version root: {}", stored.root_url);
        Ok(stored)
    }

    fn current_runtime(&self, generation: u64) -> Option<Runtime> {
        let mut state = self.runtime.lock().ok()?;
        if state.generation != generation {
            state.generation = generation;
            state.value = None;
        }
        state.value.clone()
    }

    fn proxy_file_path(&self, url_path: &str) -> Option<PathBuf> {
        let relative = safe_relative_path(url_path)?;
        Some(
            self.proxy_root
                .lock()
                .expect("Seer2 proxy root lock poisoned")
                .as_ref()?
                .join(relative),
        )
    }

    fn cache_file_path(&self, url_path: &str) -> PathBuf {
        self.cache_directory.join(cache_file_name(url_path))
    }

    fn is_file_locked(&self, key: &str) -> bool {
        self.file_locks
            .lock()
            .map_or(true, |locks| locks.contains(key))
    }

    fn lock_file(&self, key: &str) -> bool {
        self.file_locks
            .lock()
            .is_ok_and(|mut locks| locks.insert(key.to_string()))
    }

    fn unlock_file(&self, key: &str) {
        if let Ok(mut locks) = self.file_locks.lock() {
            locks.remove(key);
        }
    }

    fn spawn_cache_check(
        &self,
        client: reqwest::Client,
        bloom_path: String,
        cache_file: PathBuf,
        modified: SystemTime,
    ) {
        let server = self.clone();
        tokio::spawn(async move {
            if let Err(error) = server
                .check_cache(client, bloom_path, cache_file, modified)
                .await
            {
                tracing::warn!("Failed to revalidate Seer2 cache: {error}");
            }
        });
    }

    async fn check_cache(
        &self,
        client: reqwest::Client,
        bloom_path: String,
        cache_file: PathBuf,
        modified: SystemTime,
    ) -> Result<(), String> {
        report_cache_metric(CacheMetricKey::Checked);
        let upstream_url = self
            .legacy_upstream
            .join(bloom_path.trim_start_matches('/'))
            .map_err(|error| error.to_string())?;
        let response = client
            .get(upstream_url)
            .header(IF_MODIFIED_SINCE, httpdate::fmt_http_date(modified))
            .send()
            .await
            .map_err(|error| error.to_string())?;

        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            report_cache_metric(CacheMetricKey::Unchanged);
            return Ok(());
        }
        if response.status() != reqwest::StatusCode::OK {
            return Ok(());
        }

        let new_modified = response_modified_time(&response);
        if new_modified == Some(modified) {
            report_cache_metric(CacheMetricKey::Unchanged);
            return Ok(());
        }
        report_cache_metric(CacheMetricKey::Changed);
        let body = response
            .bytes()
            .await
            .map_err(|error| error.to_string())?
            .to_vec();

        if self.lock_file(&bloom_path) {
            let server = self.clone();
            let cache_key = bloom_path.clone();
            tokio::task::spawn_blocking(move || {
                let result = server
                    .store_cache_file(&cache_key, &cache_file, &body, new_modified)
                    .map_err(|error| error.to_string());
                server.unlock_file(&cache_key);
                result
            })
            .await
            .map_err(|error| error.to_string())??;
        }
        Ok(())
    }
}

fn build_upstream_request(
    client: &reqwest::Client,
    url: Url,
    method: NavigationMethod,
    body: Option<(Vec<u8>, String)>,
    headers: Vec<(String, String)>,
) -> reqwest::RequestBuilder {
    let mut request = match method {
        NavigationMethod::Get => client.get(url),
        NavigationMethod::Post => client.post(url),
    };
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some((body, mime)) = body {
        request = request.header("Content-Type", mime).body(body);
    }
    request
}

impl RequestInterceptor for Seer2VirtualHttp {
    fn intercept(
        &self,
        request: &Request,
        resolved_url: &Url,
        client: Option<reqwest::Client>,
    ) -> Option<OwnedFuture<InterceptedResponse, ErrorResponse>> {
        let selected = self.matching_rule(resolved_url, request.method());
        if !self.handles(resolved_url) && selected.is_none() {
            return None;
        }

        let server = self.clone();
        let url = resolved_url.clone();
        let request_url = url.to_string();
        let method = request.method();
        let request_body = request.body().clone();
        let request_headers: Vec<_> = request
            .headers()
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let monitor_id = seer2_network_monitor().begin(
            method.to_string(),
            request_url.clone(),
            HttpPreview::request(&request_headers, request_body.as_ref()),
        );
        let started = Instant::now();
        Some(Box::pin(async move {
            let result = spawn_tokio(async move {
                server
                    .dispatch(url, method, request_body, request_headers, client, selected)
                    .await
            })
            .await;
            let duration = started.elapsed().as_millis();
            seer2_network_monitor().finish(monitor_id, duration, result.as_ref());
            result
                .map(|result| result.response)
                .map_err(|error| fetch_error(&request_url, error))
        }))
    }
}

impl BloomFilter {
    fn parse(value: &str) -> Result<Self, String> {
        let mut lines = value.lines();
        let _version = lines.next();
        let function_count = lines
            .next()
            .ok_or_else(|| "Bloom filter is missing its function count".to_string())?
            .trim()
            .parse::<usize>()
            .map_err(|error| error.to_string())?;
        let encoded_bits = lines
            .next()
            .ok_or_else(|| "Bloom filter is missing its bit data".to_string())?
            .trim();
        let bits = BASE64
            .decode(encoded_bits)
            .map_err(|error| error.to_string())?;
        if function_count == 0 || bits.is_empty() {
            return Err("Bloom filter is empty".to_string());
        }
        Ok(Self {
            function_count,
            bits,
        })
    }

    fn contains(&self, value: &str) -> bool {
        let digest = md5::compute(value.as_bytes()).0;
        let first = u32::from_be_bytes(digest[0..4].try_into().unwrap_or_default())
            ^ u32::from_be_bytes(digest[4..8].try_into().unwrap_or_default());
        let increment = u32::from_be_bytes(digest[8..12].try_into().unwrap_or_default())
            ^ u32::from_be_bytes(digest[12..16].try_into().unwrap_or_default());
        let bit_count = self.bits.len() * 8;
        let mut hash = first;

        for _ in 0..self.function_count {
            let bit = hash as usize % bit_count;
            if self.bits[bit / 8] & (1 << (bit % 8)) == 0 {
                return false;
            }
            hash = hash.wrapping_add(increment);
        }
        true
    }
}

fn response(
    url: String,
    status: u16,
    body: Vec<u8>,
    source: NetworkRequestSource,
    upstream_url: Option<String>,
) -> Seer2Response {
    Seer2Response {
        headers: String::new(),
        response: InterceptedResponse {
            url,
            body,
            text_encoding: None,
            status,
            redirected: false,
        },
        source,
        upstream_url,
    }
}

fn fetch_error(url: &str, error: impl Display) -> ErrorResponse {
    ErrorResponse {
        url: url.to_string(),
        error: Error::FetchError(error.to_string()),
    }
}

fn version_root_url(ip: IpAddr) -> Result<Url, url::ParseError> {
    match ip {
        IpAddr::V4(ip) => Url::parse(&format!("http://{ip}/seer2/")),
        IpAddr::V6(ip) => Url::parse(&format!("http://[{ip}]/seer2/")),
    }
}

/// Detects synthetic/fake IPs injected by TUN/virtual-NIC proxies (e.g. Clash /
/// Mihomo / Sing-box Fake-IP mode using `198.18.0.0/15`, `100.64.0.0/10`, or
/// IPv6 ULA `fc00::/7`) as well as loopback/unspecified addresses that cannot
/// serve as the real remote version root IP.
fn is_fake_or_unusable_root_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            let is_benchmark_fake_ip = a == 198 && (b == 18 || b == 19); // 198.18.0.0/15
            let is_cgnat_fake_ip = a == 100 && (64..=127).contains(&b); // 100.64.0.0/10
            is_benchmark_fake_ip || is_cgnat_fake_ip || v4.is_loopback() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            let is_ula = (v6.segments()[0] & 0xfe00) == 0xfc00; // fc00::/7
            is_ula || v6.is_loopback() || v6.is_unspecified()
        }
    }
}

enum RuntimeLoadError {
    Network(String),
    VersionDisabled(String),
}

impl RuntimeLoadError {
    fn into_message(self) -> String {
        match self {
            Self::Network(err) | Self::VersionDisabled(err) => err,
        }
    }
}

fn version_control_key(version: &str) -> String {
    format!("{VERSION_CONTROL_PREFIX}{version}")
}

fn is_client_version_allowed(bloom: &BloomFilter, version: &str) -> bool {
    bloom.contains(&version_control_key(version))
}

fn notify_version_disabled(version: &str) {
    static NOTIFIED: AtomicBool = AtomicBool::new(false);
    if NOTIFIED.swap(true, Ordering::SeqCst) {
        return;
    }
    let version = version.to_string();
    std::thread::spawn(move || {
        let _ = webbrowser::open(SEER2_RELEASES_URL);
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("初始化失败")
            .set_description(format!(
                "当前版本 v{version} 已被禁用，建议前往发布页下载最新版本。\n\n{SEER2_RELEASES_URL}"
            ))
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
        std::process::exit(1);
    });
}

async fn fetch_bloom_runtime(
    client: &reqwest::Client,
    root_ip: IpAddr,
) -> Result<Runtime, RuntimeLoadError> {
    let root_url =
        version_root_url(root_ip).map_err(|error| RuntimeLoadError::Network(error.to_string()))?;
    let bloom_url = root_url
        .join(BLOOM_PATH.trim_start_matches('/'))
        .map_err(|error| RuntimeLoadError::Network(error.to_string()))?;

    let bloom_response = client
        .get(bloom_url.clone())
        .send()
        .await
        .map_err(|error| RuntimeLoadError::Network(error.to_string()))?;
    if !bloom_response.status().is_success() {
        return Err(RuntimeLoadError::Network(format!(
            "Version manifest request {bloom_url} returned {}",
            bloom_response.status()
        )));
    }
    let bloom_text = bloom_response
        .text()
        .await
        .map_err(|error| RuntimeLoadError::Network(error.to_string()))?;
    let bloom = BloomFilter::parse(&bloom_text).map_err(RuntimeLoadError::Network)?;
    let version = env!("CARGO_PKG_VERSION");
    if !is_client_version_allowed(&bloom, version) {
        tracing::error!(
            "Client version v{version} is disabled by the Bloom version manifest ({})",
            version_control_key(version)
        );
        notify_version_disabled(version);
        return Err(RuntimeLoadError::VersionDisabled(format!(
            "当前版本 v{version} 已被禁用，建议下载最新版本"
        )));
    }
    Ok(Runtime { root_url, bloom })
}

async fn resolve_root_ip_via_doh(client: &reqwest::Client) -> Result<IpAddr, String> {
    let mut last_error = "no DoH endpoint succeeded".to_string();
    for endpoint in DOH_JSON_ENDPOINTS {
        let response = match client
            .get(endpoint)
            .header(ACCEPT, "application/dns-json")
            .timeout(DOH_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                last_error = format!("{endpoint}: {error}");
                continue;
            }
        };
        if !response.status().is_success() {
            last_error = format!("{endpoint}: HTTP {}", response.status());
            continue;
        }
        let body = match response.text().await {
            Ok(body) => body,
            Err(error) => {
                last_error = format!("{endpoint}: {error}");
                continue;
            }
        };
        if let Some(ip) = parse_doh_json_ipv4_answers(&body).into_iter().next() {
            return Ok(ip);
        }
        last_error = format!("{endpoint}: no usable A record in DoH response");
    }
    Err(last_error)
}

/// Extracts usable IPv4 A-record addresses (`"type": 1`) from an RFC 8484 /
/// Google / AliDNS / Cloudflare DNS-over-HTTPS JSON response without extra crates.
fn parse_doh_json_ipv4_answers(json: &str) -> Vec<IpAddr> {
    let Some(answer_key_pos) = json.find("\"Answer\"") else {
        return Vec::new();
    };
    let after_key = &json[answer_key_pos + "\"Answer\"".len()..];
    let Some(array_start) = after_key.find('[') else {
        return Vec::new();
    };
    let array_slice = &after_key[array_start + 1..];

    // Walk top-level `{ ... }` objects inside `"Answer": [ ... ]`.
    let mut results = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut obj_start = None;

    for (idx, ch) in array_slice.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0
                        && let Some(start) = obj_start.take()
                    {
                        let obj = &array_slice[start..=idx];
                        if json_object_has_type_a(obj)
                            && let Some(data) = extract_json_string_field(obj, "data")
                            && let Ok(v4) = data.trim().parse::<Ipv4Addr>()
                        {
                            let ip = IpAddr::V4(v4);
                            if !is_fake_or_unusable_root_ip(ip) && !results.contains(&ip) {
                                results.push(ip);
                            }
                        }
                    }
                }
            }
            ']' if depth == 0 => break,
            _ => {}
        }
    }

    results
}

fn json_object_has_type_a(obj: &str) -> bool {
    let Some(pos) = obj.find("\"type\"") else {
        return false;
    };
    let rest = &obj[pos + "\"type\"".len()..];
    let Some(colon) = rest.find(':') else {
        return false;
    };
    let value = rest[colon + 1..].trim_start();
    let digits: String = value.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits == "1"
}

fn extract_json_string_field<'a>(obj: &'a str, field_name: &str) -> Option<&'a str> {
    let needle = format!("\"{field_name}\"");
    let pos = obj.find(&needle)?;
    let rest = &obj[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let after_open = after_colon.strip_prefix('"')?;
    let close = after_open.find('"')?;
    Some(&after_open[..close])
}

pub(crate) fn is_virtual_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("seer2.client")
        }
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

fn safe_relative_path(url_path: &str) -> Option<PathBuf> {
    let decoded = urlencoding::decode(url_path).ok()?;
    let mut relative = PathBuf::new();
    for segment in decoded.trim_start_matches(['/', '\\']).split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains('\0') || segment.contains(':') {
            return None;
        }
        relative.push(segment);
    }
    Some(relative)
}

fn cache_file_name(url_path: &str) -> String {
    let digest = md5::compute(url_path.trim_start_matches('/').as_bytes());
    let javascript_length = url_path.encode_utf16().count();
    format!("{digest:x}_{javascript_length}")
}

fn system_time_millis(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

fn response_modified_time(response: &reqwest::Response) -> Option<SystemTime> {
    response
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
}

#[derive(Default)]
struct DerivedCacheKeys {
    entries: VecDeque<(String, [u8; 24])>,
}

impl DerivedCacheKeys {
    fn get(&mut self, url_path: &str) -> Option<[u8; 24]> {
        let index = self.entries.iter().position(|(path, _)| path == url_path)?;
        let entry = self.entries.remove(index)?;
        let key = entry.1;
        self.entries.push_back(entry);
        Some(key)
    }

    fn insert(&mut self, url_path: &str, key: [u8; 24]) {
        // Another reader may have derived this key while our lock was released.
        if self.get(url_path).is_some() {
            return;
        }
        if self.entries.len() >= MAX_DERIVED_CACHE_KEYS {
            self.entries.pop_front();
        }
        self.entries.push_back((url_path.to_string(), key));
    }
}

fn derive_cache_key(url_path: &str) -> io::Result<[u8; 24]> {
    // Keys depend only on the path and fixed format parameters, so they remain
    // valid across cache-file writes, deletion and version-manifest refreshes.
    static KEYS: OnceLock<Mutex<DerivedCacheKeys>> = OnceLock::new();
    let keys = KEYS.get_or_init(|| Mutex::new(DerivedCacheKeys::default()));
    if let Some(key) = keys
        .lock()
        .expect("Seer2 cache key lock poisoned")
        .get(url_path)
    {
        return Ok(key);
    }

    // Derive outside the lock so requests for different paths can run in parallel.
    let parameters = ScryptParams::new(14, 8, 1, 24)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
    let mut key = [0; 24];
    scrypt(url_path.as_bytes(), b"salt", &parameters, &mut key)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
    keys.lock()
        .expect("Seer2 cache key lock poisoned")
        .insert(url_path, key);
    Ok(key)
}

fn read_with_decipher(url_path: &str, file_path: &Path) -> io::Result<Vec<u8>> {
    let key = derive_cache_key(url_path)?;
    let mut data = fs::read(file_path)?;
    let decrypted_length = Aes192CbcDecryptor::new(&key.into(), &[0; 16].into())
        .decrypt_padded_mut::<Pkcs7>(&mut data)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, format!("{error:?}")))?
        .len();
    data.truncate(decrypted_length);
    Ok(data)
}

fn touch_cache_file(file_path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(file_path) {
        let _ = file.set_times(FileTimes::new().set_accessed(SystemTime::now()));
    }
}

fn write_with_cipher(
    url_path: &str,
    file_path: &Path,
    body: &[u8],
    modified: Option<SystemTime>,
) -> io::Result<()> {
    let key = derive_cache_key(url_path)?;
    let padded_length = (body.len() / 16 + 1) * 16;
    let mut data = vec![0; padded_length];
    data[..body.len()].copy_from_slice(body);
    let encrypted = Aes192CbcEncryptor::new(&key.into(), &[0; 16].into())
        .encrypt_padded_mut::<Pkcs7>(&mut data, body.len())
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, format!("{error:?}")))?;

    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(file_path, encrypted)?;
    if let Some(modified) = modified {
        OpenOptions::new()
            .write(true)
            .open(file_path)?
            .set_times(FileTimes::new().set_modified(modified))?;
    }
    Ok(())
}

#[derive(Default)]
struct CachePruneResult {
    removed_files: usize,
    removed_bytes: u64,
    remaining_bytes: u64,
}

fn prune_cache_directory(directory: &Path, max_bytes: u64) -> io::Result<CachePruneResult> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    let mut total_bytes = 0_u64;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!("Unable to inspect a Seer2 cache entry: {error}");
                continue;
            }
        };
        if !is_cache_file_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(
                    "Unable to inspect Seer2 cache file {}: {error}",
                    entry.path().display()
                );
                continue;
            }
        };
        let bytes = metadata.len();
        let last_used = metadata
            .accessed()
            .or_else(|_| metadata.modified())
            .unwrap_or(UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(bytes);
        files.push((last_used, entry.path(), bytes));
    }

    let mut result = CachePruneResult {
        remaining_bytes: total_bytes,
        ..Default::default()
    };
    if total_bytes <= max_bytes {
        return Ok(result);
    }

    files.sort_unstable_by_key(|(last_used, _, _)| *last_used);
    for (_, path, bytes) in files {
        if result.remaining_bytes <= max_bytes {
            break;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                result.removed_files += 1;
                result.removed_bytes = result.removed_bytes.saturating_add(bytes);
                result.remaining_bytes = result.remaining_bytes.saturating_sub(bytes);
            }
            Err(error) => tracing::debug!(
                "Unable to remove Seer2 cache file {} during pruning: {error}",
                path.display()
            ),
        }
    }

    Ok(result)
}

fn is_cache_file_name(name: &str) -> bool {
    let Some((digest, length)) = name.split_once('_') else {
        return false;
    };
    digest.len() == 32
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !length.is_empty()
        && length.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource_rules::{Action, Config};

    #[tokio::test]
    async fn resource_rules_live_overrides_and_query_priority() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rules.json");
        let store = RuleStore::open(path.clone());
        let url = Url::parse("http://seer2.client/seer2/res/a.swf?v=3")?;
        let cache = dir.path().join("cache");
        let mut server = Seer2VirtualHttp::new(&url, cache.clone(), Some(dir.path().join("proxy")))
            .expect("virtual host");
        server.set_rules(store.clone());
        let live = server.clone();
        let src = server.proxy_file_path(url.path()).expect("valid source");
        fs::create_dir_all(src.parent().expect("proxy directory"))?;
        fs::write(&src, b"original")?;
        fs::write(src.with_file_name("b.swf"), b"rewritten")?;
        let file = dir.path().join("test file.swf");
        fs::write(&file, b"local")?;
        let mut general = Rule::new(url.as_str(), Action::File);
        general.target = file.display().to_string();
        let mut exact = Rule::new(url.as_str(), Action::Rewrite);
        exact.match_query = true;
        exact.target = "/seer2/res/b.swf".into();
        let mut reverse = Rule::new("/seer2/res/b.swf", Action::Rewrite);
        reverse.target = "/seer2/res/a.swf".into();
        store.save(Config {
            enabled: true,
            rules: vec![exact, general, reverse],
        })?;
        let get = |url| live.handle(url, NavigationMethod::Get, None, vec![], None);
        let hit = get(url.clone()).await.expect("single rewrite");
        assert_eq!(hit.response.url, url.as_str());
        assert_eq!(hit.source, NetworkRequestSource::Rewrite);
        assert_eq!(hit.response.body, b"rewritten");
        let other = url.join("?v=4")?;
        let hit = get(other.clone()).await.expect("file rule");
        assert_eq!(hit.source, NetworkRequestSource::FileRule);
        assert_eq!(hit.response.body, b"local");
        fs::write(&file, b"updated")?;
        assert_eq!(
            get(other.clone()).await.expect("fresh file").response.body,
            b"updated"
        );
        assert!(
            live.handle(other.clone(), NavigationMethod::Post, None, vec![], None)
                .await
                .is_err()
        );
        fs::remove_file(file)?;
        assert!(get(other).await.is_err());
        let mut reloaded = RuleStore::open(path).snapshot();
        assert_eq!(reloaded.rules.len(), 3);
        reloaded.enabled = false;
        store.save(reloaded)?;
        assert_eq!(get(url).await.expect("original").response.body, b"original");
        assert!(!cache.exists());
        Ok(())
    }

    #[tokio::test]
    async fn resource_rules_remote_isolated_get() -> anyhow::Result<()> {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let dir = tempfile::tempdir()?;
        let url = Url::parse("http://seer2.client/seer2/res/a.swf?original=123")?;
        let cache = dir.path().join("cache");
        let mut server = Seer2VirtualHttp::new(&url, cache.clone(), None).expect("virtual host");
        let store = RuleStore::open(dir.path().join("rules.json"));
        let mut rule = Rule::new(url.as_str(), Action::Rewrite);
        rule.target = format!("http://{address}/replacement?only=target");
        store.save(Config {
            enabled: true,
            rules: vec![rule],
        })?;
        server.set_rules(store);
        let worker = std::thread::spawn(move || -> io::Result<String> {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut buffer = [0; 4096];
            let len = stream.read(&mut buffer)?;
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest",
            )?;
            Ok(String::from_utf8_lossy(&buffer[..len]).into_owned())
        });
        let headers = vec![("Cookie".to_string(), "test=private".to_string())];
        let hit = server
            .handle(url.clone(), NavigationMethod::Get, None, headers, None)
            .await
            .expect("local HTTP");
        assert_eq!(hit.response.body, b"test");
        assert!(hit.headers.contains("content-length: 4"));
        assert_eq!(hit.response.url, url.as_str());
        let request = worker.join().expect("HTTP worker")?;
        assert!(request.starts_with("GET /replacement?only=target HTTP/1.1"));
        assert!(!request.contains("private"));
        assert!(!cache.exists());
        Ok(())
    }

    #[test]
    fn local_login_server_flag_comes_from_initial_movie_url() {
        for (query, expected) in [
            ("", false),
            ("?local=ture", true),
            ("?other=1&local=ture", true),
            ("?local=false", false),
            ("?otherlocal=ture", false),
        ] {
            let url = Url::parse(&format!("http://seer2.client/seer2/Client.swf{query}"))
                .expect("client URL");
            let server =
                Seer2VirtualHttp::new(&url, PathBuf::from("cache"), None).expect("virtual HTTP");
            let cloned = server.clone();
            assert_eq!(server.local_login_server, expected, "{query}");
            assert_eq!(cloned.local_login_server, expected);
        }
    }

    #[tokio::test]
    async fn local_login_server_overrides_only_login_configs_before_proxy_or_cache() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let url = Url::parse("http://seer2.client/seer2/Client.swf?local=ture")
            .expect("local client URL");
        let server = Seer2VirtualHttp::new(
            &url,
            directory.path().join("cache"),
            Some(directory.path().join("proxy")),
        )
        .expect("virtual HTTP");
        for host in ["cncsr2login.61.com", "sr2login.61.com", "ctsr2login.61.com"] {
            let url = Url::parse(&format!("http://seer2.client/seer2/config/ip/{host}?v=1"))
                .expect("login config URL");
            let proxy_file = server.proxy_file_path(url.path()).expect("proxy path");
            fs::create_dir_all(proxy_file.parent().expect("proxy parent")).expect("proxy dir");
            fs::write(&proxy_file, b"118.89.150.23:1863").expect("proxy file write");
            let result = server
                .handle(url.clone(), NavigationMethod::Get, None, Vec::new(), None)
                .await
                .expect("local response without a network client");
            assert_eq!(result.response.status, 200);
            assert_eq!(result.response.url, url.as_str());
            assert_eq!(result.response.body, b"127.0.0.1:5001");
            assert_eq!(result.source, NetworkRequestSource::Internal);
            assert!(result.upstream_url.is_none());
            assert_eq!(
                fs::read(proxy_file).expect("proxy file read"),
                b"118.89.150.23:1863"
            );
        }
        assert!(!server.cache_directory.exists());

        let other = Url::parse("http://seer2.client/seer2/config/ip/other.61.com")
            .expect("other config URL");
        assert!(
            server
                .handle(other, NavigationMethod::Get, None, Vec::new(), None)
                .await
                .is_err()
        );
    }

    // Node's scryptSync and AES-192-CBC, using the existing Electron cache format.
    const ENCRYPTED_CACHE_FIXTURE: [u8; 32] = [
        112, 238, 29, 203, 177, 106, 102, 107, 35, 157, 15, 198, 245, 186, 47, 106, 116, 233, 18,
        12, 90, 101, 10, 78, 214, 136, 57, 229, 237, 56, 99, 114,
    ];

    #[test]
    fn derived_cache_keys_retain_recently_used_entries() {
        let mut keys = DerivedCacheKeys::default();
        keys.insert("/first.swf", [1; 24]);
        keys.insert("/second.swf", [2; 24]);
        for index in 2..MAX_DERIVED_CACHE_KEYS {
            keys.insert(&format!("/{index}.swf"), [3; 24]);
        }
        assert_eq!(keys.get("/first.swf"), Some([1; 24]));
        keys.insert("/new.swf", [4; 24]);
        assert_eq!(keys.entries.len(), MAX_DERIVED_CACHE_KEYS);
        assert_eq!(keys.get("/second.swf"), None);
        assert_eq!(keys.get("/first.swf"), Some([1; 24]));
        assert_eq!(keys.get("/new.swf"), Some([4; 24]));
        keys.insert("/first.swf", [1; 24]);
        assert_eq!(keys.entries.len(), MAX_DERIVED_CACHE_KEYS);
    }

    #[test]
    fn encrypted_cache_is_compatible_with_node() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("cache");
        fs::write(&path, ENCRYPTED_CACHE_FIXTURE).expect("fixture write");
        assert_eq!(
            read_with_decipher("/Client.swf", &path).expect("existing cache read"),
            b"CWS virtual cache test"
        );
        write_with_cipher("/Client.swf", &path, b"CWS virtual cache test", None)
            .expect("compatible cache write");
        assert_eq!(
            fs::read(&path).expect("cache read"),
            ENCRYPTED_CACHE_FIXTURE
        );
    }

    #[test]
    #[ignore = "manual cache read timing; run alone with --ignored --exact --nocapture"]
    fn encrypted_cache_read_timing() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("cache");
        fs::write(&path, ENCRYPTED_CACHE_FIXTURE).expect("fixture write");
        for run in 1..=3 {
            let started = Instant::now();
            let body = read_with_decipher("/Client.swf", &path).expect("cache read");
            println!("cache read {run}: {:?}", started.elapsed());
            assert_eq!(body, b"CWS virtual cache test");
        }
    }

    #[test]
    fn upstream_request_preserves_post_body_and_headers() {
        let request = build_upstream_request(
            &reqwest::Client::new(),
            Url::parse("http://example.com/seer2/action").expect("action URL"),
            NavigationMethod::Post,
            Some((
                b"action=play".to_vec(),
                "application/x-www-form-urlencoded".into(),
            )),
            vec![("X-Seer2-Request".into(), "test".into())],
        )
        .build()
        .expect("upstream request");

        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(
            request.body().and_then(reqwest::Body::as_bytes),
            Some(&b"action=play"[..])
        );
        assert_eq!(
            request.headers()["Content-Type"],
            "application/x-www-form-urlencoded"
        );
        assert_eq!(request.headers()["X-Seer2-Request"], "test");
    }

    #[test]
    fn electron_cache_filename_is_compatible() {
        assert_eq!(
            cache_file_name("/seer2/Client.swf"),
            "0141acc6d6952f6d8549a7d5e4251b14_17"
        );
    }

    #[test]
    fn encrypted_cache_round_trip() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("cache");
        let expected = b"CWS virtual cache test";
        write_with_cipher("/Client.swf", &path, expected, None).expect("cache write");
        assert_eq!(
            read_with_decipher("/Client.swf", &path).expect("cache read"),
            expected
        );
    }

    #[test]
    fn network_monitor_tracks_completed_requests() {
        let monitor = NetworkMonitor::default();
        let request = HttpPreview::request(
            &[("Authorization".into(), "private".into())],
            Some(&(b"abc".to_vec(), "text/plain".into())),
        );
        let id = monitor.begin("POST".into(), "http://seer2.client/test".into(), request);
        let hit = response(
            String::new(),
            200,
            vec![0; 42],
            NetworkRequestSource::Cache,
            None,
        );
        monitor.finish(id, 12, Ok(&hit));
        let records = monitor.snapshot();
        let request = records[0].request.as_ref().expect("request preview");
        assert_eq!(request.body, b"abc");
        assert!(!request.headers.contains("private"));
        assert!(request.headers.contains("Content-Type: text/plain"));
        let response_preview = records[0].response.as_ref().expect("response preview");
        assert!(response_preview.binary);
        assert!(response_preview.headers.is_empty());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].duration_millis, Some(12));
        assert_eq!(records[0].status, Some(200));
        assert_eq!(records[0].source, NetworkRequestSource::Cache);
        assert_eq!(records[0].response_bytes, Some(42));
    }

    #[test]
    fn monitor_caps_previews_and_retains_metadata() {
        let monitor = NetworkMonitor::default();
        let data = vec![b'a'; 70_000];
        for _ in 0..=PREVIEW_BUDGET / 65536 {
            monitor.begin(
                "POST".into(),
                "/seer2/item".into(),
                HttpPreview::capture(String::new(), &data),
            );
        }
        let records = monitor.snapshot();
        assert!(records[0].request.is_none());
        assert_eq!(records[0].url, "/seer2/item");
        let preview = records
            .last()
            .expect("last record")
            .request
            .as_ref()
            .expect("latest request preview");
        assert_eq!(preview.body.len(), 65536);
        assert_eq!(preview.len, 70000);
        let swf = HttpPreview::capture(String::new(), &[b"CWS".as_slice(), &data].concat());
        assert_eq!(swf.body.len(), 4096);
        monitor.clear();
        assert!(monitor.snapshot().is_empty());
        assert_eq!(
            monitor.state.lock().expect("monitor state").preview_bytes,
            0
        );
    }

    #[test]
    fn cache_metrics_track_all_report_types() {
        let counters = CacheMetricCounters::default();
        for key in [
            CacheMetricKey::Hit,
            CacheMetricKey::Cached,
            CacheMetricKey::Expired,
            CacheMetricKey::Checked,
            CacheMetricKey::Unchanged,
            CacheMetricKey::Changed,
            CacheMetricKey::Proxy,
            CacheMetricKey::Fetch,
        ] {
            counters.report(key);
        }
        assert_eq!(
            counters.snapshot(),
            Seer2CacheMetrics {
                hit: 1,
                cached: 1,
                expired: 1,
                checked: 1,
                unchanged: 1,
                changed: 1,
                proxy: 1,
                fetch: 1,
            }
        );
    }

    #[test]
    fn clearing_file_cache_preserves_unrelated_files() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let cache_file = directory.path().join("00000000000000000000000000000000_1");
        let unrelated = directory.path().join("keep-me.txt");
        fs::write(&cache_file, [0; 8]).expect("cache file");
        fs::write(&unrelated, [0; 3]).expect("unrelated file");

        let result = clear_seer2_file_cache(directory.path()).expect("clear file cache");
        assert_eq!(
            result,
            Seer2FileCacheClearResult {
                removed_files: 1,
                removed_bytes: 8,
                failed_files: 0,
            }
        );
        assert!(!cache_file.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn cache_pruning_keeps_recent_files_under_the_limit() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let old = directory.path().join("00000000000000000000000000000000_1");
        let recent = directory.path().join("11111111111111111111111111111111_1");
        fs::write(&old, [0; 8]).expect("old cache file");
        fs::write(&recent, [0; 8]).expect("recent cache file");
        OpenOptions::new()
            .write(true)
            .open(&old)
            .expect("open old file")
            .set_times(
                FileTimes::new().set_accessed(UNIX_EPOCH + std::time::Duration::from_secs(1)),
            )
            .expect("set old access time");
        OpenOptions::new()
            .write(true)
            .open(&recent)
            .expect("open recent file")
            .set_times(
                FileTimes::new().set_accessed(UNIX_EPOCH + std::time::Duration::from_secs(2)),
            )
            .expect("set recent access time");

        let result = prune_cache_directory(directory.path(), 8).expect("prune cache");
        assert_eq!(result.removed_files, 1);
        assert!(!old.exists());
        assert!(recent.exists());
    }

    #[test]
    fn bloom_filter_uses_little_endian_bits() {
        let full = BloomFilter::parse("v1\n2\n/w==").expect("full bloom filter");
        let empty = BloomFilter::parse("v1\n2\nAA==").expect("empty bloom filter");
        assert!(full.contains("/Client.swf"));
        assert!(!empty.contains("/Client.swf"));
        assert_eq!(
            version_control_key("1.1.4"),
            "/version/seer2-next-client/v1.1.4"
        );
        assert!(is_client_version_allowed(&full, "1.1.4"));
        assert!(!is_client_version_allowed(&empty, "1.1.4"));
    }

    #[test]
    fn proxy_paths_cannot_escape_the_root() {
        assert_eq!(
            safe_relative_path("/seer2/res/a.swf"),
            Some(PathBuf::from("seer2").join("res").join("a.swf"))
        );
        assert!(safe_relative_path("/seer2/%2e%2e/secret").is_none());
        assert!(safe_relative_path("/seer2/C:/secret").is_none());
    }

    #[tokio::test]
    async fn external_rule_does_not_claim_unmatched_requests() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = RuleStore::open(dir.path().join("rules.json"));
        let url = Url::parse("https://cdn.example/seer2/res/a%20b.xml?v=42")?;
        let server = Seer2VirtualHttp::rules_only(&url, dir.path().join("cache"), store.clone())
            .expect("rules");
        let mut rule = Rule::new("", Action::File);
        rule.source = "/seer2/(.*)".into();
        rule.target = dir.path().join("files").join("$1").display().to_string();
        fs::create_dir_all(dir.path().join("files/res"))?;
        fs::write(dir.path().join("files/res/a b.xml"), "abc")?;
        store.save(Config {
            enabled: true,
            rules: vec![rule],
        })?;
        let req = Request::get(url.to_string());
        let hit = server
            .intercept(&req, &url, None)
            .expect("intercepted")
            .await
            .map_err(|_| anyhow::anyhow!("no response"))?;
        assert_eq!(hit.body, b"abc");
        assert_eq!(hit.url, url.as_str());
        assert!(server.intercept(&req, &url.join("/other")?, None).is_none());
        assert!(
            server
                .intercept(&Request::post(url.to_string(), None), &url, None)
                .is_none()
        );
        assert!(
            server
                .intercept(&req, &Url::parse("file:///seer2/foo")?, None)
                .is_none()
        );
        let unsafe_url = url.join("/seer2/%2e%2e%5coutside")?;
        assert!(
            server
                .handle(unsafe_url, NavigationMethod::Get, None, vec![], None)
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_local_http_hosts_are_intercepted() {
        let initial_url =
            Url::parse("http://127.0.0.1:7337/seer2/Client.swf").expect("initial URL");
        let server = Seer2VirtualHttp::new(&initial_url, PathBuf::from("cache"), None)
            .expect("virtual HTTP");

        assert!(server.handles(&initial_url));
        assert!(server.handles(
            &Url::parse("http://localhost:8123/seer2/config/a.xml").expect("localhost URL")
        ));
        assert!(server.handles(
            &Url::parse("http://seer2.client/seer2/config/a.xml").expect("virtual host URL")
        ));
        assert!(
            !server
                .handles(&Url::parse("http://example.com/seer2/Client.swf").expect("remote URL"))
        );
        assert!(
            !server.handles(&Url::parse("https://127.0.0.1/seer2/Client.swf").expect("HTTPS URL"))
        );

        let remote_url =
            Url::parse("http://example.com/seer2/Client.swf").expect("remote initial URL");
        assert!(Seer2VirtualHttp::new(&remote_url, PathBuf::from("cache"), None).is_err());
    }

    #[test]
    fn proxy_root_changes_apply_to_existing_interceptor_clones() {
        let url = Url::parse("http://seer2.client/seer2/Client.swf").expect("client URL");
        let server =
            Seer2VirtualHttp::new(&url, PathBuf::from("cache"), None).expect("virtual HTTP");
        let active_request_handler = server.clone();
        assert_eq!(active_request_handler.proxy_file_path(url.path()), None);

        server.set_proxy_root(Some(PathBuf::from("override")));
        assert_eq!(
            active_request_handler.proxy_file_path(url.path()),
            Some(PathBuf::from("override").join("seer2").join("Client.swf"))
        );

        server.set_proxy_root(None);
        assert_eq!(active_request_handler.proxy_file_path(url.path()), None);
    }

    #[test]
    fn detects_fake_ip_ranges() {
        assert!(is_fake_or_unusable_root_ip(
            "198.18.1.191".parse().expect("valid IP")
        ));
        assert!(is_fake_or_unusable_root_ip(
            "198.19.255.1".parse().expect("valid IP")
        ));
        assert!(is_fake_or_unusable_root_ip(
            "100.64.0.10".parse().expect("valid IP")
        ));
        assert!(is_fake_or_unusable_root_ip(
            "127.0.0.1".parse().expect("valid IP")
        ));
        assert!(is_fake_or_unusable_root_ip(
            "fc00::1".parse().expect("valid IP")
        ));
        assert!(!is_fake_or_unusable_root_ip(
            "81.70.189.57".parse().expect("valid IP")
        ));
        assert!(!is_fake_or_unusable_root_ip(
            "198.20.0.1".parse().expect("valid IP")
        ));
    }

    #[test]
    fn parses_doh_json_a_records_and_skips_cname_and_fake_ip() {
        let alidns = r#"{"Status":0,"Question":{"name":"next-client-root.733702.xyz.","type":1},"Answer":[{"name":"next-client-root.733702.xyz.","TTL":287,"type":1,"data":"81.70.189.57"}]}"#;
        assert_eq!(
            parse_doh_json_ipv4_answers(alidns),
            vec!["81.70.189.57".parse::<IpAddr>().expect("valid IP")]
        );

        let cloudflare_mixed = r#"{"Status":0,"Answer":[{"name":"a","type": 5,"data":"alias.example.com."},{"name":"alias","type": 1,"data":"198.18.0.5"},{"name":"alias","type": 1,"data":"81.70.189.57"}]}"#;
        assert_eq!(
            parse_doh_json_ipv4_answers(cloudflare_mixed),
            vec!["81.70.189.57".parse::<IpAddr>().expect("valid IP")]
        );

        assert!(parse_doh_json_ipv4_answers(r#"{"Status":3}"#).is_empty());
    }
}
