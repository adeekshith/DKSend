use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, FromRequestParts, Path, Query, State},
    http::{HeaderMap, Method, Request, StatusCode, Uri, header, request::Parts},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, get_service, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use futures_util::StreamExt;
use rand::{RngExt, distr::Alphanumeric};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{AssertSqlSafe, Pool, Row, Sqlite};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

mod archive;
mod highlight;
mod media;
use media::{FileKind, Preview};

#[derive(Clone)]
struct AppState {
    pool: Pool<Sqlite>,
    config: AppConfig,
    upload_limiter: Option<RateLimiter>,
    lookup_limiter: Option<RateLimiter>,
}

#[derive(Clone)]
struct AppConfig {
    data_dir: PathBuf,
    max_file_size: u64,
    default_expiry: Duration,
    min_expiry: Duration,
    max_expiry: Duration,
    code_min_len: usize,
    code_max_len: usize,
    code_retries: usize,
    brand_title: String,
    brand_description: String,
    upload_token: Option<String>,
    max_total_storage: Option<u64>,
    upload_rate_per_min: u32,
    lookup_rate_per_min: u32,
    host: String,
    port: u16,
    base_url: Option<String>,
    cleanup_interval: Duration,
    access_log: bool,
    trusted_proxies: Vec<IpNet>,
}

fn parse_bool(value: Option<&str>, default: bool) -> bool {
    match value {
        None => default,
        Some(raw) => {
            let normalized = raw.trim().to_ascii_lowercase();
            if normalized.is_empty() {
                default
            } else {
                !matches!(normalized.as_str(), "0" | "false" | "off" | "no")
            }
        }
    }
}

fn sanitize_log_value(value: &str) -> String {
    // ?name= is user input; a control char here is a log-injection vector
    value
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

fn access_log_line(event: &str, fields: &[(&str, &str)]) -> String {
    let mut line = format!(
        "{} event={}",
        Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        event
    );
    for (key, value) in fields {
        let clean = sanitize_log_value(value);
        if clean.is_empty() || clean.contains(' ') || clean.contains('"') || clean.contains('=') {
            let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
            line.push_str(&format!(" {key}=\"{escaped}\""));
        } else {
            line.push_str(&format!(" {key}={clean}"));
        }
    }
    line
}

fn log_access(config: &AppConfig, event: &str, fields: &[(&str, &str)]) {
    if !config.access_log {
        return;
    }
    let line = access_log_line(event, fields);
    #[cfg(test)]
    api_tests::LOGGED.with_borrow_mut(|lines| lines.push(line.clone()));
    eprintln!("{line}");
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

// Per-IP token bucket. Good enough to slow upload spam and share-code
// enumeration on a small instance; not a substitute for upstream protection.
#[derive(Clone)]
struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Arc<Mutex<HashMap<String, Bucket>>>,
}

impl RateLimiter {
    fn new(per_min: u32) -> Option<RateLimiter> {
        if per_min == 0 {
            return None;
        }
        Some(RateLimiter {
            capacity: per_min as f64,
            refill_per_sec: per_min as f64 / 60.0,
            buckets: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    // Ok, or how long until the key's bucket has a request to spare
    fn acquire(&self, key: &str) -> Result<(), Duration> {
        self.acquire_at(key, Instant::now())
    }

    fn acquire_at(&self, key: &str, now: Instant) -> Result<(), Duration> {
        self.check_at(key, now)?;
        self.charge_at(key, now);
        Ok(())
    }

    // Like acquire, without spending
    fn check(&self, key: &str) -> Result<(), Duration> {
        self.check_at(key, Instant::now())
    }

    fn check_at(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let refill = self.refill_per_sec;
        self.with_bucket(key, now, |bucket| match bucket.tokens {
            tokens if tokens >= 1.0 => Ok(()),
            tokens => Err(Duration::from_secs_f64((1.0 - tokens) / refill)),
        })
    }

    // Spends a request whether or not one is left: requests that passed the
    // check together all pay, so a burst runs the bucket into debt and waits
    // it off rather than slipping through
    fn charge(&self, key: &str) {
        self.charge_at(key, Instant::now());
    }

    fn charge_at(&self, key: &str, now: Instant) {
        self.with_bucket(key, now, |bucket| bucket.tokens -= 1.0);
    }

    // The key's bucket, refilled up to now
    fn with_bucket<T>(
        &self,
        key: &str,
        now: Instant,
        use_bucket: impl FnOnce(&mut Bucket) -> T,
    ) -> T {
        let mut buckets = self.buckets.lock().unwrap_or_else(|err| err.into_inner());
        if buckets.len() > 10_000 {
            // A fully refilled bucket behaves like a fresh one, so it can go
            let capacity = self.capacity;
            let refill = self.refill_per_sec;
            buckets.retain(|_, bucket| {
                let elapsed = now.duration_since(bucket.last).as_secs_f64();
                bucket.tokens + elapsed * refill < capacity
            });
        }
        let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: self.capacity,
            last: now,
        });
        let elapsed = now.duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.last = now;
        use_bucket(bucket)
    }
}

// How long `key` must wait, if the limiter is on and its bucket is empty;
// spends a request otherwise
fn throttled(limiter: &Option<RateLimiter>, key: &str) -> Option<Duration> {
    limiter.as_ref()?.acquire(key).err()
}

// The same check without spending: lookups pay only for misses (charge_misses)
fn blocked(limiter: &Option<RateLimiter>, key: &str) -> Option<Duration> {
    limiter.as_ref()?.check(key).err()
}

// Guessing share codes only ever finds nothing, so only a 404 or 410 spends
// lookup tokens. A recipient loading a collection's thumbnails, or resuming a
// download with Range requests, finds what it asks for and pays nothing. The
// lookup handlers still turn away a client whose misses emptied its bucket.
async fn charge_misses(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    request: Request<Body>,
    next: Next,
) -> Response {
    let client = client_ip(
        request.headers(),
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let response = next.run(request).await;
    if let (Some(limiter), StatusCode::NOT_FOUND | StatusCode::GONE) =
        (&state.lookup_limiter, response.status())
    {
        limiter.charge(&client);
    }
    response
}

// A TRUSTED_PROXIES entry: an address and prefix length (a bare IP is a /32 or /128)
#[derive(Clone, Copy, Debug, PartialEq)]
struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    fn parse(raw: &str) -> Option<IpNet> {
        let (ip, prefix) = match raw.split_once('/') {
            Some((ip, prefix)) => (ip, Some(prefix)),
            None => (raw, None),
        };
        let addr: IpAddr = ip.parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.parse::<u8>().ok().filter(|prefix| *prefix <= max)?,
            None => max,
        };
        Some(IpNet { addr, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        // to_canonical: a dual-stack listener reports IPv4 peers as ::ffff:a.b.c.d
        let (net, ip, bits) = match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                (u32::from(net) as u128, u32::from(ip) as u128, 32)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => (u128::from(net), u128::from(ip), 128),
            _ => return false,
        };
        // checked_shr: a /0 on IPv6 shifts by the full width, which >> rejects
        let shift = bits - u32::from(self.prefix);
        net.checked_shr(shift).unwrap_or(0) == ip.checked_shr(shift).unwrap_or(0)
    }
}

fn parse_trusted_proxies(raw: &str) -> Result<Vec<IpNet>, anyhow::Error> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            IpNet::parse(entry).ok_or_else(|| {
                anyhow::anyhow!(
                    "TRUSTED_PROXIES: '{entry}' is not an IP or CIDR (e.g. 172.16.0.0/12)"
                )
            })
        })
        .collect()
}

// The socket peer is the client unless TRUSTED_PROXIES vouches for it; only
// then is X-Forwarded-For worth reading. Each proxy appends the address it
// received the request from, so walking from the right, the first hop that
// isn't one of ours is the client and anything further left is client-supplied.
fn client_ip(headers: &HeaderMap, addr: Option<&SocketAddr>, trusted: &[IpNet]) -> String {
    let Some(peer) = addr.map(SocketAddr::ip) else {
        return "unknown".to_string();
    };
    let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(ip));
    let mut client = peer;
    let hops = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .rev();
    for hop in hops {
        if !is_trusted(client) {
            break;
        }
        let hop = hop.trim();
        match hop
            .parse::<IpAddr>()
            .or_else(|_| hop.parse::<SocketAddr>().map(|addr| addr.ip()))
        {
            Ok(ip) => client = ip,
            // Unparsable entry: stay on the last trusted hop rather than guess
            Err(_) => break,
        }
    }
    client.to_string()
}

// Infallible peer-address extractor. axum 0.8 dropped the blanket
// Option<ConnectInfo> support (ConnectInfo isn't an OptionalFromRequestParts),
// so this preserves the old behavior: Some(addr) when served with connect
// info, None under tower oneshot tests that don't set it.
struct ClientAddr(Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for ClientAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| *addr),
        ))
    }
}

// An upload's metadata. GET /{code} sends it to JSON clients and the upload
// reply embeds it, so the two always share field names.
#[derive(Clone, Debug, Serialize)]
struct FileInfo {
    code: String,
    filename: String,
    size_bytes: u64,
    sha256: String,
    expires_at: String,
    expires_in_seconds: i64,
    download_page_url: String,
    raw_download_url: String,
}

impl FileInfo {
    fn new(record: &UploadRecord, base_url: &str, now: DateTime<Utc>) -> FileInfo {
        let encoded_filename = urlencoding::encode(&record.original_filename);
        FileInfo {
            code: record.code.clone(),
            filename: record.original_filename.clone(),
            size_bytes: record.size_bytes,
            sha256: record.sha256_hex.clone(),
            expires_at: record.expires_at.to_rfc3339(),
            expires_in_seconds: (record.expires_at - now).num_seconds(),
            download_page_url: format!("{base_url}/{}", record.code),
            raw_download_url: format!("{base_url}/raw/{}/{encoded_filename}", record.code),
        }
    }
}

// A collection's metadata: GET /{code} sends it to JSON clients, with its
// files, and the reply to POST /collections embeds it
#[derive(Debug, Serialize)]
struct CollectionInfo {
    code: String,
    page_url: String,
    zip_url: String,
    expires_at: String,
    expires_in_seconds: i64,
}

impl CollectionInfo {
    fn new(record: &CollectionRecord, base_url: &str, now: DateTime<Utc>) -> CollectionInfo {
        CollectionInfo {
            code: record.code.clone(),
            page_url: format!("{base_url}/{}", record.code),
            zip_url: format!("{base_url}/zip/{}", record.code),
            expires_at: record.expires_at.to_rfc3339(),
            expires_in_seconds: (record.expires_at - now).num_seconds(),
        }
    }
}

#[derive(Debug, Serialize)]
struct CollectionCreated {
    success: bool,
    #[serde(flatten)]
    collection: CollectionInfo,
    delete_token: String,
    delete_url: String,
    warning: Option<String>,
}

#[derive(Debug, Serialize)]
struct CollectionListing {
    #[serde(flatten)]
    collection: CollectionInfo,
    files: Vec<FileInfo>,
}

#[derive(Clone, Debug, Serialize)]
struct UploadResponse {
    success: bool,
    #[serde(flatten)]
    file: FileInfo,
    delete_token: String,
    delete_url: String,
    warning: Option<String>,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    success: bool,
    error: ErrorBody,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    code: String,
    message: String,
}

#[derive(Debug, serde::Deserialize)]
struct UploadQuery {
    expires: Option<String>,
    name: Option<String>,
    format: Option<String>,
    output: Option<String>,
    collection: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct CollectionQuery {
    expires: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct RawQuery {
    inline: Option<String>,
}

#[derive(Debug, Clone)]
struct UploadRecord {
    code: String,
    original_filename: String,
    size_bytes: u64,
    sha256_hex: String,
    crc32: Option<u32>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    delete_token: String,
    collection: Option<String>,
}

#[derive(Debug, Clone)]
struct CollectionRecord {
    code: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    delete_token: String,
}

// What a share code names: one file, or a collection of them
enum Shared {
    File(UploadRecord),
    Collection(CollectionRecord),
}

impl Shared {
    fn expires_at(&self) -> DateTime<Utc> {
        match self {
            Shared::File(record) => record.expires_at,
            Shared::Collection(collection) => collection.expires_at,
        }
    }

    fn delete_token(&self) -> &str {
        match self {
            Shared::File(record) => &record.delete_token,
            Shared::Collection(collection) => &collection.delete_token,
        }
    }

    fn gone_message(&self) -> &'static str {
        match self {
            Shared::File(_) => "This file does not exist or is no longer available.",
            Shared::Collection(_) => "These files are no longer available.",
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct DeleteQuery {
    token: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct DeleteForm {
    token: String,
}

#[derive(Debug, serde::Deserialize)]
struct AdminForm {
    token: String,
}

enum DeleteOutcome {
    NotFound,
    Forbidden,
    Deleted(Shared),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadResponseMode {
    Json,
    Plain,
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("DKSend error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), anyhow::Error> {
    let config = load_config()?;
    let db_path = config.data_dir.join("uploads.db");
    eprintln!(
        "DKSend startup: data_dir={}, db_path={}, max_file_size={}, default_expiry_secs={}, max_expiry_secs={}, brand_title=\"{}\"",
        config.data_dir.display(),
        db_path.display(),
        config.max_file_size,
        config.default_expiry.as_secs(),
        config.max_expiry.as_secs(),
        config.brand_title
    );
    let files_dir = config.data_dir.join("files");
    fs::create_dir_all(&files_dir).await?;
    // create_dir_all is a no-op on an existing directory and never checks
    // writability, so a root-owned files/ from a pre-non-root image would
    // otherwise only fail on the first upload.
    ensure_writable(&files_dir)?;

    let pool = SqlitePoolOptions::new()
        .max_connections(10)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await?;

    eprintln!("DKSend: running migrations");
    sqlx::migrate!("./migrations").run(&pool).await?;
    eprintln!("DKSend: migrations complete");

    let brand_title = config.brand_title.clone();
    let state = AppState {
        pool,
        upload_limiter: RateLimiter::new(config.upload_rate_per_min),
        lookup_limiter: RateLimiter::new(config.lookup_rate_per_min),
        config,
    };

    let app = build_router(state.clone());

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let cleanup_state = state.clone();
    tokio::spawn(async move {
        cleanup_loop(cleanup_state, shutdown_rx).await;
    });

    let listen_addr = format!("{}:{}", state.config.host, state.config.port);
    let listener = tokio::net::TcpListener::bind(&listen_addr).await?;
    println!("{} listening on http://{listen_addr}", brand_title);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    let _ = shutdown_tx.send(true);

    Ok(())
}

fn ensure_writable(dir: &std::path::Path) -> Result<(), anyhow::Error> {
    let probe = dir.join(".write-probe");
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(anyhow::anyhow!(
            "data directory {} is not writable by the server process ({err}) — if you upgraded \
             from a root-based Docker image, run on the host: chown -R 1000:1000 <your data dir> \
             (see README, 'Upgrading from an older (root) image')",
            dir.display()
        )),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    eprintln!("DKSend: shutdown signal received, finishing in-flight requests");
}

// Asset URLs carry a content-derived version (see asset_version), so a cached
// copy can never be stale: changed bytes mean a changed URL. Without this the
// blanket no-store meant every page view re-fetched app.css, app.js, and the
// 58 KB qr.js.
const STATIC_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

fn build_router(state: AppState) -> Router {
    let misses = axum::middleware::from_fn_with_state(state.clone(), charge_misses);
    let static_service =
        get_service(ServeDir::new("static")).layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static(STATIC_CACHE_CONTROL),
        ));

    Router::new()
        .route("/", get(upload_page).put(upload_handler))
        .route("/healthz", get(healthz))
        .route(
            "/manifest.webmanifest",
            get(web_manifest).put(upload_handler_at_fixed_path),
        )
        .route(
            "/sw.js",
            get(service_worker).put(upload_handler_at_fixed_path),
        )
        .route(
            "/share",
            get(share_opened_directly)
                .post(share_without_worker)
                .put(upload_handler_at_fixed_path),
        )
        .nest_service("/static", static_service)
        .route("/raw/{code}", get(raw_download_code))
        .route("/raw/{code}/{filename}", get(raw_download_named))
        .route("/zip/{code}", get(collection_zip))
        .route(
            "/collections",
            post(create_collection).put(upload_handler_at_fixed_path),
        )
        .route("/openapi.json", get(openapi_spec))
        .route("/admin", get(admin_page).post(admin_list_action))
        .route("/admin/delete/{code}", post(admin_delete_action))
        // GET only renders the confirm page, so link prefetchers can't delete;
        // DELETE makes the delete_url from upload responses work from curl.
        .route(
            "/delete/{code}",
            get(delete_confirm_page)
                .post(delete_form_action)
                .delete(delete_api),
        )
        .route(
            "/{code}",
            get(download_page_code)
                .put(upload_handler_named)
                .delete(delete_api),
        )
        .route("/{code}/{filename}", get(download_page_named))
        .fallback(unrouted_path)
        .method_not_allowed_fallback(unrouted_method)
        .with_state(state)
        .layer(misses)
        // Pages are never cacheable: they carry expiry countdowns and, on the
        // delete-confirm and admin pages, a token. Inner layers have already
        // set their own value by the time this runs, so if_not_present leaves
        // the static assets and raw downloads alone.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        ))
}

fn load_config() -> Result<AppConfig, anyhow::Error> {
    let data_dir = env::var("DATA_DIR").unwrap_or_else(|_| "./data".to_string());
    let max_file_size = env::var("MAX_FILE_SIZE")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1024 * 1024 * 200);
    let min_expiry = Duration::from_secs(60 * 5);
    let mut max_expiry = env::var("MAX_EXPIRY")
        .ok()
        .and_then(|value| parse_duration(&value).ok())
        .unwrap_or(Duration::from_secs(60 * 60 * 24 * 7));
    if max_expiry < min_expiry {
        max_expiry = min_expiry;
    }
    let mut default_expiry = env::var("DEFAULT_EXPIRY")
        .ok()
        .and_then(|value| parse_duration(&value).ok())
        .unwrap_or(Duration::from_secs(60 * 60 * 24));
    if default_expiry < min_expiry {
        default_expiry = min_expiry;
    } else if default_expiry > max_expiry {
        default_expiry = max_expiry;
    }

    // Default heading is generic; operators can override via BRAND_TITLE
    let brand_title = env::var("BRAND_TITLE").unwrap_or_else(|_| "Send Files".to_string());
    // Tagline is empty by default; set BRAND_DESCRIPTION to add one
    let brand_description = env::var("BRAND_DESCRIPTION").unwrap_or_default();

    // Unset or empty UPLOAD_TOKEN leaves uploads open to anyone
    let upload_token = env::var("UPLOAD_TOKEN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    // Unset means unlimited total storage
    let max_total_storage = env::var("MAX_TOTAL_STORAGE")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0);

    // 0 disables the corresponding rate limiter
    let upload_rate_per_min = env::var("RATE_LIMIT_UPLOADS_PER_MIN")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(20);
    let lookup_rate_per_min = env::var("RATE_LIMIT_LOOKUPS_PER_MIN")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(60);

    let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let port = env::var("PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3000);

    // When set, BASE_URL overrides Host-header-derived URLs (use behind
    // a reverse proxy that doesn't forward the public host)
    let base_url = env::var("BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty());

    let cleanup_interval = env::var("CLEANUP_INTERVAL")
        .ok()
        .and_then(|value| parse_duration(&value).ok())
        .unwrap_or(Duration::from_secs(60 * 60))
        .max(Duration::from_secs(60));

    let access_log = parse_bool(env::var("ACCESS_LOG").ok().as_deref(), true);

    // Unset trusts no proxy: X-Forwarded-For is ignored and the peer is the client
    let trusted_proxies = parse_trusted_proxies(&env::var("TRUSTED_PROXIES").unwrap_or_default())?;

    Ok(AppConfig {
        data_dir: PathBuf::from(data_dir),
        max_file_size,
        default_expiry,
        min_expiry,
        max_expiry,
        // 34^6 is about 1.5 billion codes: out of reach for guessing at the
        // lookup rate limit. Older, shorter codes still resolve.
        code_min_len: 6,
        code_max_len: 8,
        code_retries: 5,
        brand_title,
        brand_description,
        upload_token,
        max_total_storage,
        upload_rate_per_min,
        lookup_rate_per_min,
        host,
        port,
        base_url,
        cleanup_interval,
        access_log,
        trusted_proxies,
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn upload_authorized(headers: &HeaderMap, config: &AppConfig) -> bool {
    let Some(expected) = config.upload_token.as_deref() else {
        return true;
    };
    // X-Upload-Token is the proxy-safe spelling: reverse proxies with auth
    // middleware (basic auth, Authelia, ...) often consume or reject the
    // Authorization header before the request ever reaches this server.
    if let Some(token) = headers
        .get("x-upload-token")
        .and_then(|value| value.to_str().ok())
    {
        return constant_time_eq(token.trim().as_bytes(), expected.as_bytes());
    }
    let Some(provided) = bearer_token(headers) else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if value.len() >= 7 && value[..7].eq_ignore_ascii_case("bearer ") {
        Some(value[7..].trim())
    } else {
        None
    }
}

async fn upload_handler(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Query(params): Query<UploadQuery>,
    body: Body,
) -> Response {
    handle_upload(state, client_addr, headers, params, body).await
}

async fn upload_handler_named(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path(filename): Path<String>,
    Query(mut params): Query<UploadQuery>,
    body: Body,
) -> Response {
    if params
        .name
        .as_deref()
        .map(|value| value.trim().is_empty())
        .unwrap_or(true)
    {
        params.name = Some(filename);
    }
    handle_upload(state, client_addr, headers, params, body).await
}

// The checks every upload and new collection pass first: the per-IP upload
// rate, then the server's upload token
fn refuse_upload(
    state: &AppState,
    headers: &HeaderMap,
    client: &str,
    mode: UploadResponseMode,
    event: &str,
) -> Option<Response> {
    if let Some(wait) = throttled(&state.upload_limiter, client) {
        log_access(&state.config, event, &[("ip", client), ("status", "429")]);
        return Some(rate_limited(
            upload_error(
                mode,
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests. Try again shortly.",
            ),
            wait,
        ));
    }
    if !upload_authorized(headers, &state.config) {
        log_access(&state.config, event, &[("ip", client), ("status", "401")]);
        return Some(upload_error(
            mode,
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "This server requires an upload token. Send 'X-Upload-Token: <token>' or 'Authorization: Bearer <token>'.",
        ));
    }
    None
}

const EXPIRY_FORMAT: &str = "Expiry must be in the format <number><unit>, e.g. 30m, 1h, 2d.";

// The lifetime ?expires= asks for, clamped to the server's bounds with a
// warning saying so; None when it does not parse
fn requested_lifetime(
    expires: Option<&str>,
    config: &AppConfig,
) -> Option<(Duration, Option<String>)> {
    match expires {
        None => Some((config.default_expiry, None)),
        Some(value) => parse_duration(value)
            .ok()
            .map(|duration| clamp_expiry(duration, config)),
    }
}

fn expires_after(now: DateTime<Utc>, lifetime: Duration) -> DateTime<Utc> {
    now + ChronoDuration::from_std(lifetime).unwrap_or_else(|_| ChronoDuration::seconds(0))
}

fn delete_url(base_url: &str, code: &str, token: &str) -> String {
    format!("{base_url}/delete/{code}?token={token}")
}

fn with_location(mut response: Response, url: &str) -> Response {
    if let Ok(location) = header::HeaderValue::from_str(url) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

// The header that proves an upload may join a collection: the collection's
// delete token, which only its creator holds. A header keeps it out of URLs
// and proxy logs; it could not be Authorization, which carries UPLOAD_TOKEN.
const COLLECTION_TOKEN: &str = "x-collection-token";

async fn joinable_collection(
    state: &AppState,
    code: &str,
    headers: &HeaderMap,
) -> Result<CollectionRecord, (StatusCode, &'static str, &'static str)> {
    let collection = match fetch_collection(&state.pool, code).await {
        Ok(Some(collection)) => collection,
        Ok(None) => {
            return Err((
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "No collection has this code.",
            ));
        }
        Err(_) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "SERVER_ERROR",
                "Could not load the collection.",
            ));
        }
    };
    let token = headers
        .get(COLLECTION_TOKEN)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim();
    if !delete_token_matches(token, &collection.delete_token) {
        return Err((
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "Send the collection's delete_token as X-Collection-Token to add files to it.",
        ));
    }
    if collection.expires_at <= Utc::now() {
        return Err((StatusCode::GONE, "EXPIRED", "This collection has expired."));
    }
    Ok(collection)
}

// What an upload has settled before its first byte is read
struct PreparedUpload {
    collection: Option<CollectionRecord>,
    storage_left: Option<u64>,
    filename: String,
    lifetime: Duration,
    warning: Option<String>,
    code: String,
    file_path: PathBuf,
    file: File,
}

async fn handle_upload(
    state: AppState,
    client_addr: Option<SocketAddr>,
    headers: HeaderMap,
    params: UploadQuery,
    body: Body,
) -> Response {
    let response_mode = upload_response_mode(&headers, &params);
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    match prepare_upload(&state, &headers, &params, &client, response_mode).await {
        Ok(prepared) => {
            store_upload(&state, &headers, &client, response_mode, prepared, body).await
        }
        Err(refused) => {
            discard_unread_body(&headers, body, state.config.max_file_size).await;
            refused
        }
    }
}

// Firefox and Safari, still sending a body when an early reply arrives, see
// the closed connection instead of the reply, so a refused upload's body is
// read first. A client that sent Expect: 100-continue, as curl does, has
// sent none: it waits for this reply.
async fn discard_unread_body(headers: &HeaderMap, body: Body, limit: u64) {
    let waiting = headers
        .get(header::EXPECT)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    if !waiting {
        discard_body(body, limit, DRAIN_IDLE).await;
    }
}

// Every check that can refuse an upload before its body is read
async fn prepare_upload(
    state: &AppState,
    headers: &HeaderMap,
    params: &UploadQuery,
    client: &str,
    response_mode: UploadResponseMode,
) -> Result<PreparedUpload, Response> {
    if let Some(refused) = refuse_upload(state, headers, client, response_mode, "upload") {
        return Err(refused);
    }

    let collection = match params.collection.as_deref().filter(|code| !code.is_empty()) {
        None => None,
        Some(code) => match joinable_collection(state, code, headers).await {
            Ok(collection) => Some(collection),
            Err((status, code, message)) => {
                log_access(
                    &state.config,
                    "upload",
                    &[("ip", client), ("status", status.as_str())],
                );
                return Err(upload_error(response_mode, status, code, message));
            }
        },
    };

    // Piped uploads (`curl -T -`) arrive chunked with no Content-Length; for
    // those the size, storage, and empty checks run while streaming instead.
    let content_length = match headers.get(header::CONTENT_LENGTH) {
        Some(value) => match value.to_str().ok().and_then(|v| v.parse::<u64>().ok()) {
            Some(length) => Some(length),
            None => {
                return Err(upload_error(
                    response_mode,
                    StatusCode::BAD_REQUEST,
                    "CONTENT_LENGTH_INVALID",
                    "Content-Length must be a valid number.",
                ));
            }
        },
        None => None,
    };

    if content_length == Some(0) {
        return Err(upload_error(
            response_mode,
            StatusCode::BAD_REQUEST,
            "FILE_EMPTY",
            "Cannot upload an empty file.",
        ));
    }

    if content_length.is_some_and(|length| length > state.config.max_file_size) {
        return Err(upload_error(
            response_mode,
            StatusCode::PAYLOAD_TOO_LARGE,
            "FILE_TOO_LARGE",
            "File exceeds the configured size limit.",
        ));
    }

    // Usage is summed from the DB rather than the filesystem: every live file
    // has a row. Orphaned files have none, so they don't count here until
    // sweep_orphans deletes them. Concurrent uploads can each pass this check,
    // so the cap can overshoot by up to MAX_FILE_SIZE per in-flight upload.
    let storage_left = if let Some(cap) = state.config.max_total_storage {
        let used =
            match sqlx::query_scalar::<_, i64>("SELECT COALESCE(SUM(size_bytes), 0) FROM uploads")
                .fetch_one(&state.pool)
                .await
            {
                Ok(value) => value.max(0) as u64,
                Err(_) => {
                    return Err(upload_error(
                        response_mode,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "STORAGE_CHECK_FAILED",
                        "Could not check storage usage.",
                    ));
                }
            };
        let left = cap.saturating_sub(used);
        if content_length.is_some_and(|length| length > left) {
            return Err(storage_full(&state.config, response_mode, client));
        }
        Some(left)
    } else {
        None
    };

    let filename = clean_filename(params.name.as_deref().unwrap_or_default());

    // A file in a collection lives exactly as long as the collection, so
    // ?expires= is not read for it
    let (lifetime, warning) = match &collection {
        Some(_) => (Duration::ZERO, None),
        None => match requested_lifetime(params.expires.as_deref(), &state.config) {
            Some(requested) => requested,
            None => {
                return Err(upload_error(
                    response_mode,
                    StatusCode::BAD_REQUEST,
                    "EXPIRY_INVALID",
                    EXPIRY_FORMAT,
                ));
            }
        },
    };

    let code = match generate_code(&state.pool, &state.config).await {
        Ok(code) => code,
        Err(_) => {
            return Err(upload_error(
                response_mode,
                StatusCode::INTERNAL_SERVER_ERROR,
                "CODE_GENERATION_FAILED",
                "Could not allocate a share code. Please retry.",
            ));
        }
    };

    let file_path = upload_file_path(&state.config, &code);
    let file = match File::create(&file_path).await {
        Ok(file) => file,
        Err(_) => {
            return Err(upload_error(
                response_mode,
                StatusCode::INTERNAL_SERVER_ERROR,
                "FILE_STORE_FAILED",
                "Could not store the uploaded file.",
            ));
        }
    };

    Ok(PreparedUpload {
        collection,
        storage_left,
        filename,
        lifetime,
        warning,
        code,
        file_path,
        file,
    })
}

async fn store_upload(
    state: &AppState,
    headers: &HeaderMap,
    client: &str,
    response_mode: UploadResponseMode,
    prepared: PreparedUpload,
    body: Body,
) -> Response {
    let PreparedUpload {
        collection,
        storage_left,
        filename,
        lifetime,
        warning,
        code,
        file_path,
        mut file,
    } = prepared;
    let mut size_written: u64 = 0;
    let mut hasher = Sha256::new();
    let mut crc = crc32fast::Hasher::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(bytes) => bytes,
            Err(_) => {
                let _ = fs::remove_file(&file_path).await;
                return upload_error(
                    response_mode,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "UPLOAD_STREAM_ERROR",
                    "Failed while reading the upload stream.",
                );
            }
        };
        size_written += chunk.len() as u64;
        if size_written > state.config.max_file_size {
            let _ = fs::remove_file(&file_path).await;
            return upload_error(
                response_mode,
                StatusCode::PAYLOAD_TOO_LARGE,
                "FILE_TOO_LARGE",
                "File exceeds the configured size limit.",
            );
        }
        if storage_left.is_some_and(|left| size_written > left) {
            let _ = fs::remove_file(&file_path).await;
            return storage_full(&state.config, response_mode, &client);
        }
        if file.write_all(&chunk).await.is_err() {
            let _ = fs::remove_file(&file_path).await;
            return upload_error(
                response_mode,
                StatusCode::INTERNAL_SERVER_ERROR,
                "FILE_STORE_FAILED",
                "Could not store the uploaded file.",
            );
        }
        hasher.update(&chunk);
        crc.update(&chunk);
    }
    // tokio's File reports a write error on the next call, so the last
    // chunk's error (e.g. a full disk) only surfaces here.
    if file.flush().await.is_err() {
        let _ = fs::remove_file(&file_path).await;
        return upload_error(
            response_mode,
            StatusCode::INTERNAL_SERVER_ERROR,
            "FILE_STORE_FAILED",
            "Could not store the uploaded file.",
        );
    }
    if size_written == 0 {
        let _ = fs::remove_file(&file_path).await;
        return upload_error(
            response_mode,
            StatusCode::BAD_REQUEST,
            "FILE_EMPTY",
            "Cannot upload an empty file.",
        );
    }

    // sha2 0.11's finalize() returns a hybrid_array::Array, which (unlike the
    // old generic_array) has no LowerHex impl, so format it byte by byte.
    let digest = hasher.finalize();
    let mut sha256_hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(sha256_hex, "{byte:02x}");
    }
    let now = Utc::now();
    let expires_at = match &collection {
        Some(collection) => collection.expires_at,
        None => expires_after(now, lifetime),
    };
    // Still written so the schema and older binaries stay valid; this binary
    // derives the path instead (see upload_file_path).
    let stored_path = file_path.to_string_lossy().to_string();
    let record = UploadRecord {
        code,
        original_filename: filename,
        size_bytes: size_written,
        sha256_hex,
        crc32: Some(crc.finalize()),
        created_at: now,
        expires_at,
        delete_token: generate_delete_token(),
        collection: collection.map(|collection| collection.code),
    };

    // One statement, so a collection deleted or expired while the file
    // streamed in refuses it rather than gaining a member nobody can list,
    // and a collection that took this code meanwhile refuses it too (see
    // generate_code)
    let inserted = sqlx::query(
        "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, crc32, created_at, expires_at, delete_token, collection) \
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10 \
         WHERE (?10 IS NULL OR EXISTS (SELECT 1 FROM collections WHERE code = ?10 AND expires_at > ?7)) \
         AND NOT EXISTS (SELECT 1 FROM collections WHERE code = ?1)",
    )
    .bind(&record.code)
    .bind(&record.original_filename)
    .bind(&stored_path)
    .bind(size_written as i64)
    .bind(&record.sha256_hex)
    .bind(record.crc32.map(i64::from))
    .bind(now.to_rfc3339())
    .bind(expires_at.to_rfc3339())
    .bind(&record.delete_token)
    .bind(&record.collection)
    .execute(&state.pool)
    .await;
    match inserted {
        Ok(result) if result.rows_affected() == 1 => {}
        Ok(_) if code_is_a_collection(&state.pool, &record.code).await => {
            let _ = fs::remove_file(&file_path).await;
            return upload_error(
                response_mode,
                StatusCode::INTERNAL_SERVER_ERROR,
                "CODE_GENERATION_FAILED",
                "Could not allocate a share code. Please retry.",
            );
        }
        Ok(_) => {
            let _ = fs::remove_file(&file_path).await;
            return upload_error(
                response_mode,
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "The collection was deleted or expired while this file uploaded.",
            );
        }
        Err(_) => {
            let _ = fs::remove_file(&file_path).await;
            return upload_error(
                response_mode,
                StatusCode::INTERNAL_SERVER_ERROR,
                "DB_WRITE_FAILED",
                "Could not store upload metadata.",
            );
        }
    }

    let size = size_written.to_string();
    let mut fields = vec![
        ("ip", client),
        ("status", "201"),
        ("code", record.code.as_str()),
        ("size", size.as_str()),
        ("file", record.original_filename.as_str()),
    ];
    if let Some(collection) = &record.collection {
        fields.push(("collection", collection));
    }
    log_access(&state.config, "upload", &fields);

    let base_url = resolve_base_url(&state.config, &headers);
    let delete_url = delete_url(&base_url, &record.code, &record.delete_token);
    let file = FileInfo::new(&record, &base_url, now);
    let download_page_url = file.download_page_url.clone();

    let response = match response_mode {
        UploadResponseMode::Json => json_response(
            StatusCode::CREATED,
            &UploadResponse {
                success: true,
                file,
                delete_token: record.delete_token,
                delete_url,
                warning,
            },
        ),
        UploadResponseMode::Plain => (
            StatusCode::CREATED,
            format!(
                "{download_page_url}\nsha256:{}\ndelete:{delete_url}\n",
                record.sha256_hex
            ),
        )
            .into_response(),
    };
    with_location(response, &download_page_url)
}

// A collection starts empty; files join it with PUT ?collection=<code> and
// its delete token as X-Collection-Token. Creating one counts as an upload
// for the rate limit and needs the upload token like one.
async fn create_collection(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Query(params): Query<CollectionQuery>,
) -> Response {
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let json = UploadResponseMode::Json;
    if let Some(refused) = refuse_upload(&state, &headers, &client, json, "collection") {
        return refused;
    }
    let Some((lifetime, warning)) = requested_lifetime(params.expires.as_deref(), &state.config)
    else {
        return json_error(StatusCode::BAD_REQUEST, "EXPIRY_INVALID", EXPIRY_FORMAT);
    };
    let code = match generate_code(&state.pool, &state.config).await {
        Ok(code) => code,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "CODE_GENERATION_FAILED",
                "Could not allocate a share code. Please retry.",
            );
        }
    };
    let now = Utc::now();
    let collection = CollectionRecord {
        code,
        created_at: now,
        expires_at: expires_after(now, lifetime),
        delete_token: generate_delete_token(),
    };
    // Refused if an upload took the code since generate_code checked
    let inserted = sqlx::query(
        "INSERT INTO collections (code, created_at, expires_at, delete_token) SELECT ?1, ?2, ?3, ?4 \
         WHERE NOT EXISTS (SELECT 1 FROM uploads WHERE code = ?1)",
    )
    .bind(&collection.code)
    .bind(collection.created_at.to_rfc3339())
    .bind(collection.expires_at.to_rfc3339())
    .bind(&collection.delete_token)
    .execute(&state.pool)
    .await;
    match inserted {
        Ok(result) if result.rows_affected() == 1 => {}
        Ok(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "CODE_GENERATION_FAILED",
                "Could not allocate a share code. Please retry.",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DB_WRITE_FAILED",
                "Could not store the collection.",
            );
        }
    }
    log_access(
        &state.config,
        "collection",
        &[
            ("ip", &client),
            ("status", "201"),
            ("code", &collection.code),
        ],
    );

    let base_url = resolve_base_url(&state.config, &headers);
    let info = CollectionInfo::new(&collection, &base_url, now);
    let page_url = info.page_url.clone();
    let created = CollectionCreated {
        success: true,
        collection: info,
        delete_url: delete_url(&base_url, &collection.code, &collection.delete_token),
        delete_token: collection.delete_token,
        warning,
    };
    with_location(json_response(StatusCode::CREATED, &created), &page_url)
}

// Fixed top-level paths shadow /{code}, whose PUT uploads under the path's
// name; this keeps `curl --upload-file ./sw.js host/sw.js` working.
async fn upload_handler_at_fixed_path(
    state: State<AppState>,
    client_addr: ClientAddr,
    headers: HeaderMap,
    uri: Uri,
    params: Query<UploadQuery>,
    body: Body,
) -> Response {
    let name = uri.path().trim_start_matches('/').to_string();
    upload_handler_named(state, client_addr, headers, Path(name), params, body).await
}

async fn upload_page(State(state): State<AppState>, headers: HeaderMap) -> Html<String> {
    // Pass base_url so the CLI quickstart snippet shows the actual server URL
    let base_url = resolve_base_url(&state.config, &headers);
    Html(render_upload_page(&state.config, &base_url))
}

async fn healthz(State(state): State<AppState>) -> Response {
    match sqlx::query("SELECT 1").fetch_one(&state.pool).await {
        Ok(_) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"status":"ok"}"#,
        )
            .into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"status":"error"}"#,
        )
            .into_response(),
    }
}

// base.html's light theme-color. A manifest holds a single colour; once the
// page loads, its prefers-color-scheme theme-color metas take over, so in dark
// mode only the launch splash is light.
const MANIFEST_COLOR: &str = "#f4f4f2";

// Rendered, not a static file, so an instance installs under its own
// BRAND_TITLE and the icon URLs carry the asset version. share_target puts
// the installed app in the system Share menu; sw.js takes its POST.
fn web_manifest_json(config: &AppConfig) -> serde_json::Value {
    let icon = |file: &str, size: u32, purpose: &str| {
        json!({
            "src": format!("/static/{file}?v={}", asset_version()),
            "sizes": format!("{size}x{size}"),
            "type": "image/png",
            "purpose": purpose,
        })
    };
    json!({
        "id": "/",
        "name": config.brand_title,
        "short_name": config.brand_title,
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "theme_color": MANIFEST_COLOR,
        "background_color": MANIFEST_COLOR,
        "icons": [
            icon("icon-192.png", 192, "any"),
            icon("icon-512.png", 512, "any"),
            icon("icon-maskable-512.png", 512, "maskable"),
        ],
        "share_target": {
            "action": "/share",
            "method": "POST",
            "enctype": "multipart/form-data",
            "params": {
                "title": "title",
                "text": "text",
                "url": "url",
                "files": [{ "name": "files", "accept": ["*/*"] }],
            },
        },
    })
}

async fn web_manifest(State(state): State<AppState>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        web_manifest_json(&state.config).to_string(),
    )
        .into_response()
}

// Served from the root, and not from /static, because a worker controls only
// the paths below its own URL; revalidated on every fetch so an update reaches
// users rather than sitting in /static's year-long cache.
const SERVICE_WORKER: &str = include_str!("sw.js");

async fn service_worker() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SERVICE_WORKER,
    )
        .into_response()
}

// sw.js answers POST /share inside the browser. Reaching the server means no
// worker was running (first visit, unsupported browser, cleared site data)
// and the share is lost: the upload page says so, and loading it sets the
// worker up for the next share.
async fn share_without_worker(body: Body) -> Redirect {
    discard_body(body, u64::MAX, DRAIN_IDLE).await;
    Redirect::to("/?shared=unavailable")
}

// Nothing is at /share for a GET (a bookmark, an address typed in)
async fn share_opened_directly() -> Redirect {
    Redirect::to("/")
}

// Long enough for a phone's upload to stall and recover
const DRAIN_IDLE: Duration = Duration::from_secs(30);

// A browser still sending a body doesn't follow an answer that arrives
// first: it stalls, or shows a connection reset once the server hangs up.
// So read up to `limit` bytes, and give up sooner only on a sender that
// goes quiet for `idle`.
async fn discard_body(body: Body, limit: u64, idle: Duration) {
    let mut stream = body.into_data_stream();
    let mut read = 0;
    while read < limit {
        match tokio::time::timeout(idle, stream.next()).await {
            Ok(Some(Ok(chunk))) => read += chunk.len() as u64,
            _ => break,
        }
    }
}

// Hand-written; api_tests.rs holds it to the routes and to real responses
const OPENAPI_SPEC: &str = include_str!("openapi.json");

async fn openapi_spec() -> Response {
    ([(header::CONTENT_TYPE, "application/json")], OPENAPI_SPEC).into_response()
}

// Paths and methods no route takes: the API's JSON error for clients that
// prefer it, axum's bodiless 404 or 405 for everyone else
async fn unrouted_path(headers: HeaderMap) -> Response {
    negotiated_error(
        prefers_json(&headers),
        StatusCode::NOT_FOUND,
        "NOT_FOUND",
        "No such endpoint.",
        bodiless,
    )
}

async fn unrouted_method(headers: HeaderMap) -> Response {
    negotiated_error(
        prefers_json(&headers),
        StatusCode::METHOD_NOT_ALLOWED,
        "METHOD_NOT_ALLOWED",
        "This endpoint does not take that method.",
        bodiless,
    )
}

fn bodiless(status: StatusCode, _message: &str) -> Response {
    status.into_response()
}

async fn download_page_code(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path(code): Path<String>,
) -> Response {
    download_page(state, client_addr, headers, code, None).await
}

async fn download_page_named(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path((code, filename)): Path<(String, String)>,
) -> Response {
    download_page(state, client_addr, headers, code, Some(filename)).await
}

async fn download_page(
    state: AppState,
    client_addr: Option<SocketAddr>,
    headers: HeaderMap,
    code: String,
    filename: Option<String>,
) -> Response {
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let json = prefers_json(&headers);
    let html = |status, message: &str| html_error(status, message, &state.config);

    if let Some(wait) = blocked(&state.lookup_limiter, &client) {
        log_access(&state.config, "page", &[("ip", &client), ("status", "429")]);
        return rate_limited(
            negotiated_error(
                json,
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests. Try again shortly.",
                html,
            ),
            wait,
        );
    }

    let shared = match fetch_shared(&state.pool, &code).await {
        Ok(Some(shared)) => shared,
        Ok(None) => {
            log_access(
                &state.config,
                "page",
                &[("ip", &client), ("status", "404"), ("code", &code)],
            );
            return negotiated_error(
                json,
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "This file does not exist.",
                html,
            );
        }
        Err(_) => {
            return negotiated_error(
                json,
                StatusCode::INTERNAL_SERVER_ERROR,
                "SERVER_ERROR",
                "Something went wrong while loading this file.",
                html,
            );
        }
    };

    if shared.expires_at() <= Utc::now() {
        log_access(
            &state.config,
            "page",
            &[("ip", &client), ("status", "410"), ("code", &code)],
        );
        return negotiated_error(
            json,
            StatusCode::GONE,
            "EXPIRED",
            shared.gone_message(),
            html,
        );
    }

    let base_url = resolve_base_url(&state.config, &headers);
    let record = match shared {
        Shared::File(record) => record,
        Shared::Collection(collection) => {
            return collection_page(
                &state,
                &client,
                json,
                collection,
                filename.is_some(),
                &base_url,
            )
            .await;
        }
    };
    // The filename in the URL is cosmetic, so JSON clients get no redirect
    if json {
        log_access(
            &state.config,
            "page",
            &[("ip", &client), ("status", "200"), ("code", &code)],
        );
        return json_response(
            StatusCode::OK,
            &FileInfo::new(&record, &base_url, Utc::now()),
        );
    }

    let canonical_filename = record.original_filename.clone();
    let encoded = urlencoding::encode(&canonical_filename);
    let canonical_url = format!("{base_url}/{code}/{encoded}");

    if filename.as_deref() != Some(&canonical_filename) {
        // No log line here: the redirect's follow-up GET logs the page view
        return Redirect::temporary(&canonical_url).into_response();
    }

    log_access(
        &state.config,
        "page",
        &[("ip", &client), ("status", "200"), ("code", &code)],
    );
    // Read small files whole so text can be shown inline; of anything larger
    // only the head that tells its kind, to keep a big upload out of memory.
    let text_fits = record.size_bytes <= INLINE_TEXT_LIMIT;
    let read_limit = if text_fits {
        INLINE_TEXT_LIMIT
    } else {
        media::SNIFF_LEN
    };
    let contents = read_prefix(&upload_file_path(&state.config, &record.code), read_limit)
        .await
        .ok();
    let kind = contents.as_deref().and_then(media::sniff);
    let text = match (kind, text_fits) {
        (None, true) => contents.as_deref().and_then(inline_text),
        _ => None,
    };
    Html(render_download_page(
        &record,
        &base_url,
        text,
        kind,
        &state.config,
    ))
    .into_response()
}

// A collection's page lives at /{code}: there is no filename to canonicalize
async fn collection_page(
    state: &AppState,
    client: &str,
    json: bool,
    collection: CollectionRecord,
    named: bool,
    base_url: &str,
) -> Response {
    let files = match fetch_collection_files(&state.pool, &collection.code).await {
        Ok(files) => files,
        Err(_) => {
            return negotiated_error(
                json,
                StatusCode::INTERNAL_SERVER_ERROR,
                "SERVER_ERROR",
                "Something went wrong while loading these files.",
                |status, message| html_error(status, message, &state.config),
            );
        }
    };
    if !json && named {
        return Redirect::temporary(&format!("{base_url}/{}", collection.code)).into_response();
    }
    log_access(
        &state.config,
        "page",
        &[
            ("ip", client),
            ("status", "200"),
            ("code", &collection.code),
        ],
    );
    if json {
        let now = Utc::now();
        let listing = CollectionListing {
            collection: CollectionInfo::new(&collection, base_url, now),
            files: files
                .iter()
                .map(|file| FileInfo::new(file, base_url, now))
                .collect(),
        };
        return json_response(StatusCode::OK, &listing);
    }
    let mut kinds = Vec::with_capacity(files.len());
    for file in &files {
        let head = read_prefix(
            &upload_file_path(&state.config, &file.code),
            media::SNIFF_LEN,
        )
        .await;
        kinds.push(head.ok().as_deref().and_then(media::sniff));
    }
    Html(render_collection_page(
        &collection,
        &files,
        &kinds,
        base_url,
        &state.config,
    ))
    .into_response()
}

// Download all: one lookup for the whole archive, however many files
async fn collection_zip(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path(code): Path<String>,
) -> Response {
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let json = prefers_json(&headers);
    let log = |status: &str| {
        log_access(
            &state.config,
            "zip",
            &[("ip", &client), ("status", status), ("code", &code)],
        );
    };
    let server_error = || {
        negotiated_error(
            json,
            StatusCode::INTERNAL_SERVER_ERROR,
            "SERVER_ERROR",
            "Server error.",
            plain_error,
        )
    };

    if let Some(wait) = blocked(&state.lookup_limiter, &client) {
        log("429");
        return rate_limited(
            negotiated_error(
                json,
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests. Try again shortly.",
                plain_error,
            ),
            wait,
        );
    }

    let collection = match fetch_collection(&state.pool, &code).await {
        Ok(Some(collection)) => collection,
        Ok(None) => {
            log("404");
            return negotiated_error(
                json,
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Not found.",
                plain_error,
            );
        }
        Err(_) => return server_error(),
    };
    if collection.expires_at <= Utc::now() {
        log("410");
        return negotiated_error(
            json,
            StatusCode::GONE,
            "EXPIRED",
            "These files are no longer available.",
            plain_error,
        );
    }
    let Some(archive) = fetch_collection_files(&state.pool, &code)
        .await
        .ok()
        .and_then(|files| collection_archive(&state.config, files))
    else {
        return server_error();
    };

    let (etag, len) = (archive.etag(), archive.len());
    let (status, range) = match requested_range(&headers, &etag, len) {
        ByteRange::Whole => (StatusCode::OK, 0..len),
        ByteRange::Part(range) => (StatusCode::PARTIAL_CONTENT, range),
        ByteRange::Unsatisfiable => {
            log("416");
            // Bodiless for curl -C -, which reads it as already complete
            let empty = |status: StatusCode, _: &str| {
                (status, [(header::CONTENT_TYPE, "application/octet-stream")]).into_response()
            };
            let mut refused = negotiated_error(
                json,
                StatusCode::RANGE_NOT_SATISFIABLE,
                "RANGE_NOT_SATISFIABLE",
                "The range starts past the end of the archive.",
                empty,
            );
            if let Ok(size) = header::HeaderValue::from_str(&format!("bytes */{len}")) {
                refused.headers_mut().insert(header::CONTENT_RANGE, size);
            }
            return refused;
        }
    };

    log(status.as_str());
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_LENGTH, range.end - range.start)
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition("attachment", &format!("{code}.zip")),
        )
        .header(header::CACHE_CONTROL, "private, max-age=0")
        .header(header::ETAG, &etag)
        .header(header::ACCEPT_RANGES, "bytes");
    if status == StatusCode::PARTIAL_CONTENT {
        let content_range = format!("bytes {}-{}/{len}", range.start, range.end - 1);
        response = response.header(header::CONTENT_RANGE, content_range);
    }
    response
        .body(Body::from_stream(archive.into_stream(range)))
        .unwrap_or_else(|_| server_error())
}

enum ByteRange {
    Whole,
    Part(std::ops::Range<u64>),
    Unsatisfiable,
}

// The single byte range asked for, so a long Download all can resume. Range
// is honoured only for one range, and only if If-Range, when sent, names the
// current ETag (RFC 9110 §13.1.5, §14.2); anything else gets it all.
fn requested_range(headers: &HeaderMap, etag: &str, len: u64) -> ByteRange {
    let Some(spec) = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().strip_prefix("bytes="))
    else {
        return ByteRange::Whole;
    };
    let stale = headers
        .get(header::IF_RANGE)
        .is_some_and(|validator| validator.as_bytes() != etag.as_bytes());
    let Some((first, last)) = spec
        .split_once('-')
        .filter(|_| !stale && !spec.contains(','))
    else {
        return ByteRange::Whole;
    };
    let range = match (first.trim().parse::<u64>(), last.trim().parse::<u64>()) {
        (Ok(first), Ok(last)) if first <= last => first..len.min(last + 1),
        (Ok(first), Err(_)) if last.trim().is_empty() => first..len,
        (Err(_), Ok(suffix)) if first.trim().is_empty() => len.saturating_sub(suffix)..len,
        _ => return ByteRange::Whole,
    };
    if range.is_empty() {
        ByteRange::Unsatisfiable
    } else {
        ByteRange::Part(range)
    }
}

// None if a member lacks a CRC-32, which only uploads from before collections
// existed do, and they never join one
fn collection_archive(config: &AppConfig, files: Vec<UploadRecord>) -> Option<archive::Archive> {
    let names = archive::entry_names(files.iter().map(|file| file.original_filename.as_str()));
    let entries = files
        .into_iter()
        .zip(names)
        .map(|(file, name)| {
            Some(archive::Entry {
                name,
                path: upload_file_path(config, &file.code),
                size: file.size_bytes,
                crc32: file.crc32?,
                modified: file.created_at,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(archive::Archive::new(entries))
}

async fn raw_download_code(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    method: Method,
    headers: HeaderMap,
    Path(code): Path<String>,
    Query(params): Query<RawQuery>,
) -> Response {
    raw_download(state, client_addr, method, headers, code, params).await
}

async fn raw_download_named(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    method: Method,
    headers: HeaderMap,
    Path((code, _filename)): Path<(String, String)>,
    Query(params): Query<RawQuery>,
) -> Response {
    raw_download(state, client_addr, method, headers, code, params).await
}

async fn raw_download(
    state: AppState,
    client_addr: Option<SocketAddr>,
    method: Method,
    mut headers: HeaderMap,
    code: String,
    params: RawQuery,
) -> Response {
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let json = prefers_json(&headers);
    let not_found = || {
        log_access(
            &state.config,
            "download",
            &[("ip", &client), ("status", "404"), ("code", &code)],
        );
        negotiated_error(
            json,
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Not found.",
            plain_error,
        )
    };

    if let Some(wait) = blocked(&state.lookup_limiter, &client) {
        log_access(
            &state.config,
            "download",
            &[("ip", &client), ("status", "429")],
        );
        return rate_limited(
            negotiated_error(
                json,
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests. Try again shortly.",
                plain_error,
            ),
            wait,
        );
    }

    let record = match fetch_upload(&state.pool, &code).await {
        Ok(Some(record)) => record,
        Ok(None) => return not_found(),
        Err(_) => {
            return negotiated_error(
                json,
                StatusCode::INTERNAL_SERVER_ERROR,
                "SERVER_ERROR",
                "Server error.",
                plain_error,
            );
        }
    };

    if record.expires_at <= Utc::now() {
        log_access(
            &state.config,
            "download",
            &[("ip", &client), ("status", "410"), ("code", &code)],
        );
        return negotiated_error(
            json,
            StatusCode::GONE,
            "EXPIRED",
            "This file does not exist or is no longer available.",
            plain_error,
        );
    }

    // ServeFile answers Range, HEAD and conditional requests, so an interrupted
    // download resumes (curl -C -, a browser's resume) instead of restarting.
    let validators = HashValidators::from_sha256_hex(&record.sha256_hex);
    let file_path = upload_file_path(&state.config, &record.code);
    let serve = async |headers: HeaderMap| {
        let mut request = Request::new(Body::empty());
        *request.method_mut() = method.clone();
        *request.headers_mut() = headers;
        let mut served = ServeFile::new(&file_path).try_call(request).await;
        if let (Ok(response), Some(validators)) = (&mut served, &validators) {
            validators.apply(response.headers_mut());
        }
        served.map(|response| response.map(Body::new))
    };
    let decided = validators.as_ref().and_then(|validators| {
        let mut response = validators
            .decide_preconditions(&mut headers)?
            .into_response();
        validators.apply(response.headers_mut());
        Some(response)
    });
    let mut served = match decided {
        Some(response) => Ok(response),
        None => serve(headers.clone()).await,
    };
    // tower-http ignores If-Range. Honour it (RFC 9110 §13.1.5) so a resume
    // validated against another file, such as a code reissued after expiry,
    // gets the whole new file instead of its tail spliced onto the old one.
    let stale_resume = match (&served, headers.get(header::IF_RANGE)) {
        (Ok(response), Some(if_range)) => {
            response.status() == StatusCode::PARTIAL_CONTENT
                && ![header::ETAG, header::LAST_MODIFIED]
                    .iter()
                    .any(|name| response.headers().get(name) == Some(if_range))
        }
        _ => false,
    };
    if stale_resume {
        headers.remove(header::RANGE);
        served = serve(headers).await;
    }
    let mut response = match served {
        Ok(response) if response.status() != StatusCode::NOT_FOUND => response,
        _ => return not_found(),
    };

    let status = response.status();
    log_access(
        &state.config,
        "download",
        &[
            ("ip", &client),
            ("status", status.as_str()),
            ("code", &code),
        ],
    );
    // Everyone else keeps ServeFile's bodiless 412 and 416
    match status {
        StatusCode::PRECONDITION_FAILED if json => {
            return json_error(
                StatusCode::PRECONDITION_FAILED,
                "PRECONDITION_FAILED",
                "The file does not match the request's preconditions.",
            );
        }
        StatusCode::RANGE_NOT_SATISFIABLE if json => {
            let mut error = json_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "RANGE_NOT_SATISFIABLE",
                "The range starts past the end of the file.",
            );
            if let Some(range) = response.headers_mut().remove(header::CONTENT_RANGE) {
                error.headers_mut().insert(header::CONTENT_RANGE, range);
            }
            return error;
        }
        _ => {}
    }
    // A 304 carries the type too: caches update the stored response from it.
    // 412 and 416 carry no file, so they stay as they are for every request.
    let inline = match status {
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
            if parse_bool(params.inline.as_deref(), false) =>
        {
            inline_type(&file_path).await
        }
        _ => None,
    };
    let headers = response.headers_mut();
    let (content_type, disposition) = match inline {
        Some(inline) => {
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                header::HeaderValue::from_static("nosniff"),
            );
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                header::HeaderValue::from_static(INLINE_CSP),
            );
            (inline.mime, "inline")
        }
        None => ("application/octet-stream", "attachment"),
    };
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        content_disposition(disposition, &record.original_filename),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, max-age=0"),
    );

    response
}

// One policy for every inline type; Chrome's PDF viewer works under it as a
// top-level page. Chrome's own player for a video opened on its own does not,
// as it re-fetches the file with CORS from the sandbox's opaque origin. The
// page's <video> and <audio> are unaffected: a media response's policy is
// never applied.
const INLINE_CSP: &str = "sandbox; default-src 'none'; frame-ancestors 'none'";

// The upload's allowlisted type, if it has one, read from its first bytes
async fn inline_type(path: &std::path::Path) -> Option<&'static media::Inline> {
    let head = read_prefix(path, media::SNIFF_LEN).await.ok()?;
    media::sniff(&head)?.inline.as_ref()
}

async fn read_prefix(path: &std::path::Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .await?
        .take(limit)
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

const REPR_DIGEST: header::HeaderName = header::HeaderName::from_static("repr-digest");

// The SHA-256 taken at upload, as a strong ETag and an RFC 9530 Repr-Digest.
// Rows from before hashes were stored have none and keep ServeFile's ETag.
struct HashValidators {
    etag: header::HeaderValue,
    repr_digest: header::HeaderValue,
}

impl HashValidators {
    fn from_sha256_hex(hex: &str) -> Option<HashValidators> {
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let digest = (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .ok()?;
        Some(HashValidators {
            etag: header::HeaderValue::from_str(&format!("\"{hex}\"")).ok()?,
            repr_digest: header::HeaderValue::from_str(&format!(
                "sha-256=:{}:",
                BASE64.encode(digest)
            ))
            .ok()?,
        })
    }

    fn apply(&self, headers: &mut HeaderMap) {
        headers.insert(header::ETAG, self.etag.clone());
        headers.insert(REPR_DIGEST, self.repr_digest.clone());
    }

    // ServeFile compares If-Match and If-None-Match with its own mtime ETag,
    // so they are decided here and removed, along with the date check each
    // one overrides (RFC 9110 §13.2.2). Returns the status a client's
    // precondition settles the request with, if it does.
    fn decide_preconditions(&self, headers: &mut HeaderMap) -> Option<StatusCode> {
        if let Some(if_match) = headers.remove(header::IF_MATCH) {
            headers.remove(header::IF_UNMODIFIED_SINCE);
            if !self.listed_in(&if_match, false) {
                return Some(StatusCode::PRECONDITION_FAILED);
            }
        }
        if let Some(if_none_match) = headers.remove(header::IF_NONE_MATCH) {
            headers.remove(header::IF_MODIFIED_SINCE);
            if self.listed_in(&if_none_match, true) {
                return Some(StatusCode::NOT_MODIFIED);
            }
        }
        None
    }

    // "*", or this ETag among the listed ones. If-None-Match compares weakly,
    // so there it also matches with W/ in front (RFC 9110 §8.8.3.2).
    fn listed_in(&self, list: &header::HeaderValue, weak: bool) -> bool {
        let list = list.to_str().unwrap_or_default();
        list.trim() == "*"
            || list.split(',').map(str::trim).any(|tag| {
                let tag = if weak {
                    tag.strip_prefix("W/").unwrap_or(tag)
                } else {
                    tag
                };
                tag.as_bytes() == self.etag.as_bytes()
            })
    }
}

// RFC 6266: a quoted ASCII fallback for clients that only read filename=
// (curl -J among them), then the exact UTF-8 name in filename*, which browsers
// prefer. The fallback replaces anything that could end the quoted string or
// the header line, path separators, and %, which some clients decode.
fn content_disposition(disposition: &'static str, filename: &str) -> header::HeaderValue {
    let fallback: String = filename
        .chars()
        .map(|ch| match ch {
            '"' | '\\' | '%' | '/' => '_',
            ' '..='~' => ch,
            _ => '_',
        })
        .collect();
    let value = format!(
        "{disposition}; filename=\"{fallback}\"; filename*=UTF-8''{}",
        urlencoding::encode(filename)
    );
    header::HeaderValue::from_str(&value)
        .unwrap_or_else(|_| header::HeaderValue::from_static(disposition))
}

// Bidi controls reorder how a name displays: "invoice\u{202E}fdp.exe" reads as
// "invoiceexe.pdf". Control characters can hide or break up a name. Both go,
// and the name is otherwise kept exactly as given.
fn clean_filename(name: &str) -> String {
    let cleaned: String = name.chars().filter(|&ch| !hides_or_reorders(ch)).collect();
    match cleaned.trim() {
        "" => "file".to_string(),
        trimmed => trimmed.to_string(),
    }
}

fn hides_or_reorders(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
        )
}

fn generate_delete_token() -> String {
    // 62^32 possibilities: long enough that no uniqueness check is needed
    rand::rng()
        .sample_iter(Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

// Removes the upload unconditionally — callers are responsible for
// authorization (per-file token or admin token).
async fn delete_record(state: &AppState, record: &UploadRecord) -> Result<(), anyhow::Error> {
    // DB row first, then the file — same order and reasoning as the cleanup sweep
    sqlx::query("DELETE FROM uploads WHERE code = ?")
        .bind(&record.code)
        .execute(&state.pool)
        .await?;
    let _ = fs::remove_file(upload_file_path(&state.config, &record.code)).await;
    Ok(())
}

// Removes a collection and every file in it, unconditionally like
// delete_record. The collection's row goes first, so an upload still joining
// it is refused by its insert (see handle_upload) instead of left behind.
async fn delete_collection(state: &AppState, code: &str) -> Result<(), anyhow::Error> {
    sqlx::query("DELETE FROM collections WHERE code = ?")
        .bind(code)
        .execute(&state.pool)
        .await?;
    let files =
        sqlx::query_scalar::<_, String>("DELETE FROM uploads WHERE collection = ? RETURNING code")
            .bind(code)
            .fetch_all(&state.pool)
            .await?;
    remove_stored_files(state, &files).await;
    Ok(())
}

async fn remove_stored_files(state: &AppState, codes: &[String]) {
    for code in codes {
        if let Err(err) = fs::remove_file(upload_file_path(&state.config, code)).await {
            eprintln!("failed to remove the stored file of {code}: {err}");
        }
    }
}

// Rows from before the delete-token migration store an empty token and must
// stay undeletable; without the emptiness check an empty token would match.
// The admin page may still delete legacy rows; the public API must not.
fn delete_token_matches(provided: &str, stored: &str) -> bool {
    !stored.is_empty() && constant_time_eq(provided.as_bytes(), stored.as_bytes())
}

async fn perform_delete(
    state: &AppState,
    code: &str,
    token: &str,
) -> Result<DeleteOutcome, anyhow::Error> {
    let Some(shared) = fetch_shared(&state.pool, code).await? else {
        return Ok(DeleteOutcome::NotFound);
    };
    if !delete_token_matches(token, shared.delete_token()) {
        return Ok(DeleteOutcome::Forbidden);
    }
    match &shared {
        Shared::File(record) => delete_record(state, record).await?,
        Shared::Collection(collection) => delete_collection(state, &collection.code).await?,
    }
    Ok(DeleteOutcome::Deleted(shared))
}

// ?token=, or else an Authorization: Bearer header, which keeps the token out
// of URLs and proxy logs. A non-empty ?token= wins, so a delete_url still
// works behind a proxy that adds a bearer token of its own.
fn delete_token<'a>(params: &'a DeleteQuery, headers: &'a HeaderMap) -> &'a str {
    params
        .token
        .as_deref()
        .filter(|token| !token.is_empty())
        .or_else(|| bearer_token(headers))
        .unwrap_or_default()
}

// Maps a delete attempt to (http status label, outcome label) for the access log
fn delete_outcome_parts(
    outcome: &Result<DeleteOutcome, anyhow::Error>,
) -> (&'static str, &'static str) {
    match outcome {
        Ok(DeleteOutcome::Deleted(_)) => ("200", "deleted"),
        Ok(DeleteOutcome::NotFound) => ("404", "not_found"),
        Ok(DeleteOutcome::Forbidden) => ("403", "forbidden"),
        Err(_) => ("500", "error"),
    }
}

async fn delete_api(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path(code): Path<String>,
    Query(params): Query<DeleteQuery>,
) -> Response {
    let outcome = perform_delete(&state, &code, delete_token(&params, &headers)).await;
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let (status, label) = delete_outcome_parts(&outcome);
    log_access(
        &state.config,
        "delete",
        &[
            ("ip", &client),
            ("status", status),
            ("code", &code),
            ("outcome", label),
        ],
    );
    match outcome {
        Ok(DeleteOutcome::Deleted(_)) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "success": true, "code": code }),
        ),
        Ok(DeleteOutcome::NotFound) => json_error(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "File not found or already deleted.",
        ),
        Ok(DeleteOutcome::Forbidden) => {
            json_error(StatusCode::FORBIDDEN, "FORBIDDEN", "Invalid delete token.")
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SERVER_ERROR",
            "Could not delete the file.",
        ),
    }
}

async fn delete_confirm_page(
    State(state): State<AppState>,
    Path(code): Path<String>,
    Query(params): Query<DeleteQuery>,
) -> Response {
    let token = params.token.unwrap_or_default();
    let shared = match fetch_shared(&state.pool, &code).await {
        Ok(Some(shared)) => shared,
        Ok(None) => {
            return html_error(
                StatusCode::NOT_FOUND,
                "This file does not exist or was already deleted.",
                &state.config,
            );
        }
        Err(_) => {
            return html_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong while loading this file.",
                &state.config,
            );
        }
    };
    // Validate before rendering; the page never deletes on GET so link
    // prefetchers cannot remove files.
    if !delete_token_matches(&token, shared.delete_token()) {
        return html_error(StatusCode::FORBIDDEN, "Invalid delete link.", &state.config);
    }
    let page = match shared {
        Shared::File(record) => render_delete_page(&record, &state.config),
        Shared::Collection(collection) => {
            match fetch_collection_files(&state.pool, &collection.code).await {
                Ok(files) => render_collection_delete_page(&collection, &files, &state.config),
                Err(_) => {
                    return html_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Something went wrong while loading these files.",
                        &state.config,
                    );
                }
            }
        }
    };
    Html(page).into_response()
}

async fn delete_form_action(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path(code): Path<String>,
    axum::Form(form): axum::Form<DeleteForm>,
) -> Response {
    let outcome = perform_delete(&state, &code, &form.token).await;
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    let (status, label) = delete_outcome_parts(&outcome);
    log_access(
        &state.config,
        "delete",
        &[
            ("ip", &client),
            ("status", status),
            ("code", &code),
            ("outcome", label),
        ],
    );
    match outcome {
        Ok(DeleteOutcome::Deleted(Shared::File(_))) => {
            html_error(StatusCode::OK, "File deleted.", &state.config)
        }
        Ok(DeleteOutcome::Deleted(Shared::Collection(_))) => {
            html_error(StatusCode::OK, "All files deleted.", &state.config)
        }
        Ok(DeleteOutcome::NotFound) => html_error(
            StatusCode::NOT_FOUND,
            "This file does not exist or was already deleted.",
            &state.config,
        ),
        Ok(DeleteOutcome::Forbidden) => html_error(
            StatusCode::FORBIDDEN,
            "Invalid delete token.",
            &state.config,
        ),
        Err(_) => html_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not delete the file.",
            &state.config,
        ),
    }
}

fn admin_enabled(config: &AppConfig) -> bool {
    config.upload_token.is_some()
}

fn admin_token_valid(config: &AppConfig, token: &str) -> bool {
    config
        .upload_token
        .as_deref()
        .map(|expected| constant_time_eq(token.as_bytes(), expected.as_bytes()))
        .unwrap_or(false)
}

// With no UPLOAD_TOKEN there is no credential to gate on, so the admin
// endpoints simply do not exist.
fn admin_not_found(state: &AppState) -> Response {
    html_error(
        StatusCode::NOT_FOUND,
        "This page does not exist.",
        &state.config,
    )
}

async fn admin_page(State(state): State<AppState>) -> Response {
    if !admin_enabled(&state.config) {
        return admin_not_found(&state);
    }
    Html(render_admin_login(&state.config)).into_response()
}

async fn admin_list_action(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    axum::Form(form): axum::Form<AdminForm>,
) -> Response {
    if !admin_enabled(&state.config) {
        return admin_not_found(&state);
    }
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    if let Some(wait) = throttled(&state.lookup_limiter, &client) {
        log_access(
            &state.config,
            "admin",
            &[("ip", &client), ("status", "429")],
        );
        return rate_limited(
            html_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many requests. Try again shortly.",
                &state.config,
            ),
            wait,
        );
    }
    if !admin_token_valid(&state.config, &form.token) {
        log_access(
            &state.config,
            "admin",
            &[("ip", &client), ("status", "403")],
        );
        return html_error(StatusCode::FORBIDDEN, "Invalid admin token.", &state.config);
    }
    log_access(
        &state.config,
        "admin",
        &[("ip", &client), ("status", "200")],
    );
    admin_table_response(&state, &form.token).await
}

async fn admin_delete_action(
    State(state): State<AppState>,
    ClientAddr(client_addr): ClientAddr,
    headers: HeaderMap,
    Path(code): Path<String>,
    axum::Form(form): axum::Form<AdminForm>,
) -> Response {
    if !admin_enabled(&state.config) {
        return admin_not_found(&state);
    }
    let client = client_ip(
        &headers,
        client_addr.as_ref(),
        &state.config.trusted_proxies,
    );
    if let Some(wait) = throttled(&state.lookup_limiter, &client) {
        log_access(
            &state.config,
            "admin_delete",
            &[("ip", &client), ("status", "429"), ("code", &code)],
        );
        return rate_limited(
            html_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many requests. Try again shortly.",
                &state.config,
            ),
            wait,
        );
    }
    if !admin_token_valid(&state.config, &form.token) {
        log_access(
            &state.config,
            "admin_delete",
            &[("ip", &client), ("status", "403"), ("code", &code)],
        );
        return html_error(StatusCode::FORBIDDEN, "Invalid admin token.", &state.config);
    }

    match fetch_upload(&state.pool, &code).await {
        Ok(Some(record)) => {
            // The admin token authorizes deletion of any upload, including
            // legacy rows that have no per-file delete token.
            if delete_record(&state, &record).await.is_err() {
                return html_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not delete the file.",
                    &state.config,
                );
            }
            log_access(
                &state.config,
                "admin_delete",
                &[
                    ("ip", &client),
                    ("status", "200"),
                    ("code", &code),
                    ("outcome", "deleted"),
                ],
            );
            admin_table_response(&state, &form.token).await
        }
        Ok(None) => {
            log_access(
                &state.config,
                "admin_delete",
                &[("ip", &client), ("status", "404"), ("code", &code)],
            );
            html_error(
                StatusCode::NOT_FOUND,
                "This file does not exist or was already deleted.",
                &state.config,
            )
        }
        Err(_) => html_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not delete the file.",
            &state.config,
        ),
    }
}

// Renders the uploads table after a successful token check. The token is
// echoed into hidden form fields, so the response must never be cached.
async fn admin_table_response(state: &AppState, token: &str) -> Response {
    match fetch_active_uploads(&state.pool).await {
        Ok(records) => {
            let mut response =
                Html(render_admin_list(&state.config, &records, token)).into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }
        Err(_) => html_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not load uploads.",
            &state.config,
        ),
    }
}

// Every upload lives at DATA_DIR/files/<code>, and has since the first version.
// The path is derived from the record's code rather than read from the
// stored_path column, which holds whatever DATA_DIR was at upload time: with
// the default relative ./data, a different working directory or a moved data
// dir broke every download.
fn upload_file_path(config: &AppConfig, code: &str) -> PathBuf {
    config.data_dir.join("files").join(code)
}

const UPLOAD_COLUMNS: &str = "code, original_filename, size_bytes, sha256_hex, crc32, created_at, expires_at, \
     delete_token, collection";

fn record_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<UploadRecord, anyhow::Error> {
    let created_at: String = row.try_get("created_at")?;
    let expires_at: String = row.try_get("expires_at")?;
    Ok(UploadRecord {
        code: row.try_get("code")?,
        // Rows from before names were cleaned at upload display cleaned too
        original_filename: clean_filename(&row.try_get::<String, _>("original_filename")?),
        size_bytes: row.try_get::<i64, _>("size_bytes")? as u64,
        sha256_hex: row.try_get("sha256_hex")?,
        crc32: row
            .try_get::<Option<i64>, _>("crc32")?
            .map(|crc| crc as u32),
        created_at: parse_datetime(&created_at)?,
        expires_at: parse_datetime(&expires_at)?,
        delete_token: row.try_get("delete_token")?,
        collection: row.try_get("collection")?,
    })
}

async fn fetch_upload(
    pool: &Pool<Sqlite>,
    code: &str,
) -> Result<Option<UploadRecord>, anyhow::Error> {
    // AssertSqlSafe: the only interpolated value is the UPLOAD_COLUMNS const,
    // not user input (sqlx 0.9 requires impl SqlSafeStr for query()).
    let row = sqlx::query(AssertSqlSafe(format!(
        "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE code = ?"
    )))
    .bind(code)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    Ok(Some(record_from_row(&row)?))
}

async fn fetch_collection(
    pool: &Pool<Sqlite>,
    code: &str,
) -> Result<Option<CollectionRecord>, anyhow::Error> {
    let row = sqlx::query(
        "SELECT code, created_at, expires_at, delete_token FROM collections WHERE code = ?",
    )
    .bind(code)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(CollectionRecord {
        code: row.try_get("code")?,
        created_at: parse_datetime(&row.try_get::<String, _>("created_at")?)?,
        expires_at: parse_datetime(&row.try_get::<String, _>("expires_at")?)?,
        delete_token: row.try_get("delete_token")?,
    }))
}

// In the order they joined
async fn fetch_collection_files(
    pool: &Pool<Sqlite>,
    code: &str,
) -> Result<Vec<UploadRecord>, anyhow::Error> {
    let rows = sqlx::query(AssertSqlSafe(format!(
        "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE collection = ? ORDER BY created_at, code"
    )))
    .bind(code)
    .fetch_all(pool)
    .await?;
    rows.iter().map(record_from_row).collect()
}

async fn code_is_a_collection(pool: &Pool<Sqlite>, code: &str) -> bool {
    matches!(fetch_collection(pool, code).await, Ok(Some(_)))
}

async fn fetch_shared(pool: &Pool<Sqlite>, code: &str) -> Result<Option<Shared>, anyhow::Error> {
    if let Some(record) = fetch_upload(pool, code).await? {
        return Ok(Some(Shared::File(record)));
    }
    Ok(fetch_collection(pool, code).await?.map(Shared::Collection))
}

async fn fetch_active_uploads(pool: &Pool<Sqlite>) -> Result<Vec<UploadRecord>, anyhow::Error> {
    let rows = sqlx::query(AssertSqlSafe(format!(
        "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE expires_at > ? ORDER BY created_at DESC"
    )))
    .bind(Utc::now().to_rfc3339())
    .fetch_all(pool)
    .await?;
    rows.iter().map(record_from_row).collect()
}

// Orphans are files under files/ with no row: left by a kill mid-upload or a
// remove_file that failed. An upload still in progress has no row either, but
// every write moves its mtime, so only files untouched this long are taken.
const ORPHAN_MIN_AGE: Duration = Duration::from_secs(60 * 60 * 24);

async fn sweep_orphans(state: &AppState) -> Result<usize, anyhow::Error> {
    let codes: HashSet<String> = sqlx::query_scalar::<_, String>("SELECT code FROM uploads")
        .fetch_all(&state.pool)
        .await?
        .into_iter()
        .collect();
    let mut entries = fs::read_dir(state.config.data_dir.join("files")).await?;
    let mut removed = 0;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Codes never start with a dot; .write-probe and the like aren't uploads
        if name.starts_with('.') || codes.contains(&*name) {
            continue;
        }
        let stale = entry.metadata().await.is_ok_and(|meta| {
            meta.is_file()
                && meta
                    .modified()
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age >= ORPHAN_MIN_AGE)
        });
        if !stale {
            continue;
        }
        match fs::remove_file(entry.path()).await {
            Ok(()) => removed += 1,
            Err(err) => eprintln!("cleanup: failed to remove orphan {name}: {err}"),
        }
    }
    Ok(removed)
}

async fn cleanup_loop(state: AppState, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(state.config.cleanup_interval);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = shutdown_rx.changed() => break,
        }
        sweep(&state).await;
    }
}

async fn sweep(state: &AppState) {
    match sweep_orphans(state).await {
        Ok(0) => {}
        Ok(count) => eprintln!("cleanup: removed {count} orphaned file(s)"),
        Err(err) => eprintln!("cleanup: orphan sweep failed: {err}"),
    }
    match sweep_expired_uploads(state).await {
        Ok(0) => {}
        Ok(count) => eprintln!("cleanup: removed {count} expired upload(s)"),
        Err(err) => eprintln!("cleanup: expired upload sweep failed: {err}"),
    }
    match sweep_collections(state).await {
        Ok(0) => {}
        Ok(count) => eprintln!("cleanup: removed {count} expired or empty collection(s)"),
        Err(err) => eprintln!("cleanup: collection sweep failed: {err}"),
    }
}

async fn sweep_expired_uploads(state: &AppState) -> Result<usize, anyhow::Error> {
    // Records first: orphaned files on disk are less harmful than dangling
    // records pointing to missing files, and sweep_orphans takes the former.
    let codes =
        sqlx::query_scalar::<_, String>("DELETE FROM uploads WHERE expires_at <= ? RETURNING code")
            .bind(Utc::now().to_rfc3339())
            .fetch_all(&state.pool)
            .await?;
    remove_stored_files(state, &codes).await;
    Ok(codes.len())
}

// Long enough for the first file of a new collection to arrive: the web page
// sends it at once, and an hour covers a MAX_FILE_SIZE upload on a slow link.
const EMPTY_COLLECTION_GRACE: Duration = Duration::from_secs(60 * 60);

// Expired collections, and empty ones past the grace: all their files were
// deleted one by one, or none ever arrived
async fn sweep_collections(state: &AppState) -> Result<usize, anyhow::Error> {
    let now = Utc::now();
    let created_before = now - ChronoDuration::from_std(EMPTY_COLLECTION_GRACE)?;
    let codes = sqlx::query_scalar::<_, String>(
        "SELECT code FROM collections WHERE expires_at <= ?1 \
         OR (created_at <= ?2 AND NOT EXISTS (SELECT 1 FROM uploads WHERE uploads.collection = collections.code))",
    )
    .bind(now.to_rfc3339())
    .bind(created_before.to_rfc3339())
    .fetch_all(&state.pool)
    .await?;
    for code in &codes {
        delete_collection(state, code).await?;
    }
    Ok(codes.len())
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = ErrorResponse {
        success: false,
        error: ErrorBody {
            code: code.to_string(),
            message: message.to_string(),
        },
    };
    json_response(status, &body)
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let body = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string());
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn upload_error(
    mode: UploadResponseMode,
    status: StatusCode,
    code: &str,
    message: &str,
) -> Response {
    match mode {
        UploadResponseMode::Json => json_error(status, code, message),
        UploadResponseMode::Plain => plain_error(status, message),
    }
}

fn storage_full(config: &AppConfig, mode: UploadResponseMode, client: &str) -> Response {
    log_access(config, "upload", &[("ip", client), ("status", "507")]);
    upload_error(
        mode,
        StatusCode::INSUFFICIENT_STORAGE,
        "STORAGE_FULL",
        "Server storage is full. Try again later.",
    )
}

fn plain_error(status: StatusCode, message: &str) -> Response {
    (status, message.to_string()).into_response()
}

// Whole seconds, rounded up: a retry a fraction early would be refused again
fn rate_limited(mut response: Response, wait: Duration) -> Response {
    let seconds = wait.as_secs_f64().ceil().max(1.0) as u64;
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
    response
}

fn html_error(status: StatusCode, message: &str, config: &AppConfig) -> Response {
    let page = ErrorTemplate {
        chrome: PageChrome::new(config),
        message: message.to_string(),
    }
    .render_page();
    (status, Html(page)).into_response()
}

// The API's JSON error for a client that prefers JSON; anyone else gets the
// endpoint's usual plain-text or HTML error.
fn negotiated_error(
    json: bool,
    status: StatusCode,
    code: &str,
    message: &str,
    usual: impl FnOnce(StatusCode, &str) -> Response,
) -> Response {
    if json {
        json_error(status, code, message)
    } else {
        usual(status, message)
    }
}

// Whether the client ranks application/json above text/html. curl's */* ranks
// them level and browsers rank HTML first, so both keep text and HTML.
fn prefers_json(headers: &HeaderMap) -> bool {
    let json = accept_rank(headers, "application", "json");
    json.0 > 0.0 && json > accept_rank(headers, "text", "html")
}

// (q, specificity) of the Accept range that governs a media type: the most
// specific match sets its q (RFC 9110 §12.5.1). Specificity breaks a tie in q,
// so naming application/json beats reaching text/html only through */*.
fn accept_rank(headers: &HeaderMap, kind: &str, subtype: &str) -> (f32, u8) {
    let mut rank = None;
    let ranges = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','));
    for range in ranges {
        let range = range.to_ascii_lowercase();
        let mut params = range.split(';');
        let Some((range_kind, range_subtype)) =
            params.next().and_then(|media| media.trim().split_once('/'))
        else {
            continue;
        };
        let specificity = match (range_kind, range_subtype) {
            (k, s) if k == kind && s == subtype => 2,
            (k, "*") if k == kind => 1,
            ("*", "*") => 0,
            _ => continue,
        };
        if rank.is_some_and(|(_, best)| best >= specificity) {
            continue;
        }
        let q = params
            .find_map(|param| param.trim().strip_prefix("q="))
            .and_then(|q| q.trim().parse().ok())
            .unwrap_or(1.0);
        rank = Some((q, specificity));
    }
    rank.unwrap_or((0.0, 0))
}

fn parse_duration(input: &str) -> Result<Duration, anyhow::Error> {
    // Split off the last char, not the last byte: ?expires= is user input and
    // a multi-byte final char would panic split_at.
    let mut chars = input.trim().chars();
    let unit = chars.next_back().ok_or_else(|| anyhow::anyhow!("empty"))?;
    let value: u64 = chars.as_str().parse()?;
    let unit_secs = match unit {
        'm' => 60,
        'h' => 60 * 60,
        'd' => 60 * 60 * 24,
        _ => anyhow::bail!("invalid unit"),
    };
    let seconds = value
        .checked_mul(unit_secs)
        .ok_or_else(|| anyhow::anyhow!("too large"))?;
    Ok(Duration::from_secs(seconds))
}

fn clamp_expiry(duration: Duration, config: &AppConfig) -> (Duration, Option<String>) {
    if duration < config.min_expiry {
        return (
            config.min_expiry,
            Some(format!(
                "Expiry was below minimum; adjusted to {}.",
                duration_short(config.min_expiry)
            )),
        );
    }
    if duration > config.max_expiry {
        return (
            config.max_expiry,
            Some(format!(
                "Expiry exceeded maximum; adjusted to {}.",
                duration_short(config.max_expiry)
            )),
        );
    }
    (duration, None)
}

fn duration_short(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}m", secs / 60)
    }
}

// Path segments with routing meaning must never be handed out as share codes
const RESERVED_CODES: &[&str] = &[
    "raw",
    "static",
    "healthz",
    "delete",
    "admin",
    "share",
    "zip",
    "collections",
];

fn is_reserved_code(code: &str) -> bool {
    RESERVED_CODES.contains(&code)
}

async fn generate_code(pool: &Pool<Sqlite>, config: &AppConfig) -> Result<String, anyhow::Error> {
    let mut length = config.code_min_len;
    while length <= config.code_max_len {
        for _ in 0..config.code_retries {
            let code = random_code(length);
            if is_reserved_code(&code) {
                continue;
            }
            // Files and collections share one namespace: /{code} resolves either.
            // No constraint spans the two tables, so each insert also checks
            // the other in the same statement, which SQLite runs as one
            // write: of two picks of one code at once, only one lands.
            let exists = sqlx::query("SELECT 1 FROM uploads WHERE code = ?1 UNION ALL SELECT 1 FROM collections WHERE code = ?1")
                .bind(&code)
                .fetch_optional(pool)
                .await?
                .is_some();
            if !exists {
                return Ok(code);
            }
        }
        length += 1;
    }
    Err(anyhow::anyhow!("code space exhausted"))
}

// Lowercase letters and digits minus the look-alike o and 0
const CODE_ALPHABET: &[u8] = b"abcdefghijklmnpqrstuvwxyz123456789";

fn random_code(length: usize) -> String {
    let mut rng = rand::rng();
    (0..length)
        .map(|_| CODE_ALPHABET[rng.random_range(0..CODE_ALPHABET.len())] as char)
        .collect()
}

fn parse_datetime(value: &str) -> Result<DateTime<Utc>, anyhow::Error> {
    let parsed = DateTime::parse_from_rfc3339(value)?;
    Ok(parsed.with_timezone(&Utc))
}

fn resolve_base_url(config: &AppConfig, headers: &HeaderMap) -> String {
    if let Some(base_url) = &config.base_url {
        return base_url.clone();
    }
    base_url_from_headers(headers)
}

fn base_url_from_headers(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost:3000");
    format!("{scheme}://{host}")
}

fn upload_response_mode(headers: &HeaderMap, params: &UploadQuery) -> UploadResponseMode {
    let forced = params
        .output
        .as_deref()
        .or(params.format.as_deref())
        .map(|value| value.trim().to_ascii_lowercase());
    if let Some(value) = forced {
        if value == "plain" || value == "text" {
            return UploadResponseMode::Plain;
        }
        if value == "json" {
            return UploadResponseMode::Json;
        }
    }

    if let Some(accept) = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
    {
        let accept_lower = accept.to_ascii_lowercase();
        let wants_plain = accept_lower
            .split(',')
            .any(|value| value.trim().starts_with("text/plain"));
        let wants_json = accept_lower.contains("application/json");
        if wants_plain && !wants_json {
            return UploadResponseMode::Plain;
        }
    }

    UploadResponseMode::Json
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut idx = 0;
    while size >= 1024.0 && idx < UNITS.len() - 1 {
        size /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} {}", bytes, UNITS[idx])
    } else {
        format!("{:.1} {}", size, UNITS[idx])
    }
}

fn format_duration(duration: ChronoDuration) -> String {
    let seconds = duration.num_seconds();
    if seconds <= 0 {
        return "Expired".to_string();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{} minutes", minutes.max(1));
    }
    let hours = minutes / 60;
    if hours < 48 {
        return format!("{} hours", hours);
    }
    let days = hours / 24;
    format!("{} days", days)
}

// Askama renders into a String and only fails on a formatter error, which for
// a String sink cannot happen. Panicking here keeps every call site free of an
// error path it could not act on anyway.
trait RenderPage: askama::Template {
    fn render_page(&self) -> String {
        self.render()
            .expect("compiled template must render into a String")
    }
}
impl<T: askama::Template> RenderPage for T {}

// Every /static file a page loads or the manifest links to. Hashed together
// into one version, so a change to any of them busts every asset URL — simpler
// than per-file versions and the assets always ship as a set.
const STATIC_ASSETS: [&str; 10] = [
    "app.css",
    "app.js",
    "qr.js",
    "prism.js",
    "highlight.js",
    "highlight-worker.js",
    "icon-192.png",
    "icon-512.png",
    "icon-maskable-512.png",
    "apple-touch-icon.png",
];

// Static assets are served immutable for a year, so the version in their URL
// must change whenever their bytes do. Deriving it from a content hash removes
// the hand-maintained bump that let app.css sit at ?v=12 in five templates
// while app.js had moved on to ?v=14.
fn asset_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let mut hasher = Sha256::new();
            for name in STATIC_ASSETS {
                match std::fs::read(std::path::Path::new("static").join(name)) {
                    Ok(bytes) => hasher.update(&bytes),
                    // A missing asset is already a 404 at request time; hash
                    // the name so startup still succeeds with a stable value.
                    Err(_) => hasher.update(name.as_bytes()),
                }
            }
            let mut hex = String::with_capacity(12);
            for byte in hasher.finalize().iter().take(6) {
                let _ = write!(hex, "{byte:02x}");
            }
            hex
        })
        .as_str()
}

// Page-level chrome that every template inherits through base.html. Grouping it
// means new head content is one struct field rather than one per page struct.
struct PageChrome {
    title: String,
    // BRAND_DESCRIPTION lives here rather than on each page struct: it used to
    // be passed to the upload page by a render function whose template had no
    // slot for it, so the configured tagline silently never appeared. Rendering
    // it from the shared layout means one place decides, for every page.
    description: String,
    asset_v: &'static str,
}

impl PageChrome {
    fn new(config: &AppConfig) -> Self {
        Self {
            title: config.brand_title.clone(),
            description: config.brand_description.clone(),
            asset_v: asset_version(),
        }
    }
}

// The expiry dropdown mirrors server config: the empty value means "let the
// server apply DEFAULT_EXPIRY", followed by standard choices that fit within
// the configured bounds.
struct ExpiryChoice {
    value: String,
    label: String,
}

fn expiry_choices(config: &AppConfig) -> Vec<ExpiryChoice> {
    let candidates = [
        Duration::from_secs(60 * 30),
        Duration::from_secs(60 * 60),
        Duration::from_secs(60 * 60 * 24),
        Duration::from_secs(60 * 60 * 24 * 7),
    ];
    let mut choices = vec![ExpiryChoice {
        value: String::new(),
        label: format!("{} (default)", duration_short(config.default_expiry)),
    }];
    for candidate in candidates {
        if candidate < config.min_expiry
            || candidate > config.max_expiry
            || candidate == config.default_expiry
        {
            continue;
        }
        let label = duration_short(candidate);
        choices.push(ExpiryChoice {
            value: label.clone(),
            label,
        });
    }
    choices
}

#[derive(askama::Template)]
#[template(path = "error.html")]
struct ErrorTemplate {
    chrome: PageChrome,
    message: String,
}

#[derive(askama::Template)]
#[template(path = "upload.html")]
struct UploadTemplate {
    chrome: PageChrome,
    auth_required: bool,
    auth_snippet: String,
    max_file_size: u64,
    site_url: String,
    expiry_choices: Vec<ExpiryChoice>,
}

struct AdminRow {
    code: String,
    collection: Option<String>,
    filename: String,
    size: String,
    created: String,
    expires: String,
}

#[derive(askama::Template)]
#[template(path = "admin.html")]
struct AdminTemplate {
    chrome: PageChrome,
    // Echoed into each row's delete form, so it is carried once per page
    // rather than per row.
    token: String,
    // None renders the login form; Some renders the upload table, which may
    // legitimately be empty.
    uploads: Option<Vec<AdminRow>>,
}

#[derive(askama::Template)]
#[template(path = "delete.html")]
struct DeleteTemplate {
    chrome: PageChrome,
    // A filename, or a collection's "N files"
    heading: String,
    size: String,
    code: String,
    token: String,
    collection: bool,
}

#[derive(askama::Template)]
#[template(path = "download.html")]
struct DownloadTemplate<'a> {
    chrome: PageChrome,
    filename: String,
    size: String,
    created_at: String,
    created_at_utc: String,
    expires_in: String,
    download_url: String,
    download_page_url: String,
    sha256_hex: String,
    kind: Option<&'static FileKind>,
    kind_warning: Option<String>,
    media: Option<MediaPreview>,
    preview: Option<TextPreview<'a>>,
}

#[derive(askama::Template)]
#[template(path = "collection.html")]
struct CollectionTemplate {
    chrome: PageChrome,
    heading: String,
    total_size: String,
    created_at: String,
    created_at_utc: String,
    expires_in: String,
    page_url: String,
    zip_url: String,
    tiles: Vec<Tile>,
}

// One file in a collection's grid. Paths, not URLs, as for MediaPreview.
struct Tile {
    name: String,
    size: String,
    page_path: String,
    thumbnail: Option<String>,
    kind: String,
}

// An upload the browser shows itself, from the inline variant of /raw. The
// URL is a path so it stays same-origin whatever BASE_URL says.
struct MediaPreview {
    kind: Preview,
    url: String,
    // An image over MAX_IMAGE_PREVIEW_BYTES: linked like a PDF instead
    too_big: bool,
}

impl MediaPreview {
    fn linked(&self) -> bool {
        self.kind == Preview::Pdf || self.too_big
    }
}

// Past this many lines the preview is one plain block: a file of newlines
// under INLINE_TEXT_LIMIT would otherwise render megabytes of per-line spans.
const MAX_NUMBERED_LINES: usize = 5_000;

mod filters {
    use askama::filters::{Html, Safe, escape};

    // HTML-escapes the preview text and writes each CR as &#13;. The parser
    // turns a raw CR LF or lone CR into LF but keeps a CR given as a reference,
    // so textContent, which Copy reads, keeps the upload's line endings.
    #[askama::filter_fn]
    pub fn keep_cr(
        text: impl std::fmt::Display,
        _: &dyn askama::Values,
    ) -> askama::Result<Safe<String>> {
        Ok(Safe(escape(text, Html)?.to_string().replace('\r', "&#13;")))
    }
}

struct TextPreview<'a> {
    text: &'a str,
    line_count: usize,
    // Each line keeps its own newline, so the spans concatenate back to `text`
    // and the copy button, which reads textContent, copies the upload as is.
    lines: Option<Vec<&'a str>>,
    gutter_digits: u32,
    // The Prism grammar the browser colours the text with
    language: Option<&'static str>,
}

impl<'a> TextPreview<'a> {
    fn new(text: &'a str, filename: &str) -> Self {
        let line_count = text.split_inclusive('\n').count();
        let numbered = line_count <= MAX_NUMBERED_LINES;
        TextPreview {
            text,
            line_count,
            lines: numbered.then(|| text.split_inclusive('\n').collect()),
            gutter_digits: line_count.max(1).ilog10() + 1,
            language: highlight::language_for(filename)
                .filter(|_| numbered && text.len() <= highlight::MAX_BYTES),
        }
    }

    fn line_label(&self) -> String {
        match self.line_count {
            1 => "1 line".to_string(),
            count => format!("{count} lines"),
        }
    }
}

fn render_upload_page(config: &AppConfig, base_url: &str) -> String {
    let auth_required = config.upload_token.is_some();
    UploadTemplate {
        chrome: PageChrome::new(config),
        auth_required,
        // The page only learns whether a token is needed, never the token
        // itself. The quickstart shows the proxy-safe header (see
        // upload_authorized). Askama escapes it on the way out.
        auth_snippet: if auth_required {
            " -H 'X-Upload-Token: <token>'".to_string()
        } else {
            String::new()
        },
        max_file_size: config.max_file_size,
        // site_url is injected so the CLI quickstart shows the actual server URL
        site_url: base_url.to_string(),
        expiry_choices: expiry_choices(config),
    }
    .render_page()
}

fn render_admin_login(config: &AppConfig) -> String {
    AdminTemplate {
        chrome: PageChrome::new(config),
        token: String::new(),
        uploads: None,
    }
    .render_page()
}

fn render_admin_list(config: &AppConfig, records: &[UploadRecord], token: &str) -> String {
    let now = Utc::now();
    let uploads = records
        .iter()
        .map(|record| AdminRow {
            code: record.code.clone(),
            collection: record.collection.clone(),
            filename: record.original_filename.clone(),
            size: human_size(record.size_bytes),
            created: record.created_at.format("%Y-%m-%d %H:%M").to_string(),
            expires: format_duration(record.expires_at - now),
        })
        .collect();
    AdminTemplate {
        chrome: PageChrome::new(config),
        token: token.to_string(),
        uploads: Some(uploads),
    }
    .render_page()
}

fn render_delete_page(record: &UploadRecord, config: &AppConfig) -> String {
    DeleteTemplate {
        chrome: PageChrome::new(config),
        heading: record.original_filename.clone(),
        size: human_size(record.size_bytes),
        code: record.code.clone(),
        token: record.delete_token.clone(),
        collection: false,
    }
    .render_page()
}

fn render_collection_delete_page(
    collection: &CollectionRecord,
    files: &[UploadRecord],
    config: &AppConfig,
) -> String {
    DeleteTemplate {
        chrome: PageChrome::new(config),
        heading: files_label(files.len()),
        size: human_size(total_size(files)),
        code: collection.code.clone(),
        token: collection.delete_token.clone(),
        collection: true,
    }
    .render_page()
}

fn files_label(count: usize) -> String {
    match count {
        1 => "1 file".to_string(),
        count => format!("{count} files"),
    }
}

fn total_size(files: &[UploadRecord]) -> u64 {
    files.iter().map(|file| file.size_bytes).sum()
}

// Cap on how much of an upload we read to show inline on the download page.
const INLINE_TEXT_LIMIT: u64 = 256 * 1024;

// An <img> fetches the whole file on every page view, and a huge one can stall
// the tab. Video and audio fetch only their metadata, so they have no cap.
const MAX_IMAGE_PREVIEW_MB: u64 = 25;
const MAX_IMAGE_PREVIEW_BYTES: u64 = MAX_IMAGE_PREVIEW_MB * 1024 * 1024;

// Returns the upload's text when it is displayable: valid UTF-8 and not
// binary (a NUL byte is the cheap, reliable "this is binary" signal).
fn inline_text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

fn render_download_page(
    record: &UploadRecord,
    base_url: &str,
    text: Option<&str>,
    kind: Option<&'static FileKind>,
    config: &AppConfig,
) -> String {
    let encoded = urlencoding::encode(&record.original_filename);
    let media = kind
        .and_then(|kind| kind.inline.as_ref())
        .map(|inline| MediaPreview {
            kind: inline.preview,
            url: format!("/raw/{}/{}?inline=1", record.code, encoded),
            too_big: inline.preview == Preview::Image
                && record.size_bytes > MAX_IMAGE_PREVIEW_BYTES,
        });
    DownloadTemplate {
        chrome: PageChrome::new(config),
        filename: record.original_filename.clone(),
        size: human_size(record.size_bytes),
        created_at: machine_time(record.created_at),
        created_at_utc: readable_time(record.created_at),
        expires_in: format_duration(record.expires_at - Utc::now()),
        download_url: format!("{base_url}/raw/{}/{}", record.code, encoded),
        download_page_url: format!("{base_url}/{}", record.code),
        sha256_hex: record.sha256_hex.clone(),
        kind,
        kind_warning: kind.and_then(|kind| media::name_mismatch(&record.original_filename, kind)),
        media,
        // The template escapes the text into a <pre>; the copy button reads it
        // back from the element via data-copy-from, so the content is never
        // duplicated into an attribute.
        preview: text.map(|text| TextPreview::new(text, &record.original_filename)),
    }
    .render_page()
}

fn render_collection_page(
    collection: &CollectionRecord,
    files: &[UploadRecord],
    kinds: &[Option<&'static FileKind>],
    base_url: &str,
    config: &AppConfig,
) -> String {
    let tiles = files
        .iter()
        .zip(kinds)
        .map(|(file, kind)| {
            let encoded = urlencoding::encode(&file.original_filename);
            let image = kind
                .and_then(|kind| kind.inline.as_ref())
                .is_some_and(|inline| inline.preview == Preview::Image);
            Tile {
                name: file.original_filename.clone(),
                size: human_size(file.size_bytes),
                page_path: format!("/{}/{encoded}", file.code),
                thumbnail: (image && file.size_bytes <= MAX_IMAGE_PREVIEW_BYTES)
                    .then(|| format!("/raw/{}/{encoded}?inline=1", file.code)),
                kind: tile_kind(&file.original_filename, *kind),
            }
        })
        .collect();
    let now = Utc::now();
    let links = CollectionInfo::new(collection, base_url, now);
    CollectionTemplate {
        chrome: PageChrome::new(config),
        heading: files_label(files.len()),
        total_size: human_size(total_size(files)),
        created_at: machine_time(collection.created_at),
        created_at_utc: readable_time(collection.created_at),
        expires_in: format_duration(collection.expires_at - now),
        page_url: links.page_url,
        zip_url: links.zip_url,
        tiles,
    }
    .render_page()
}

// For <time datetime>, which app.js shows as relative time
fn machine_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

// What a page shows without JS
fn readable_time(at: DateTime<Utc>) -> String {
    at.format("%-d %b %Y, %H:%M UTC").to_string()
}

// What a tile without a thumbnail says the file is: the sniffed kind, or
// failing that the name's extension, as a file manager's icon would
fn tile_kind(name: &str, kind: Option<&'static FileKind>) -> String {
    if let Some(kind) = kind {
        return kind.label.to_string();
    }
    match name.rsplit_once('.') {
        Some((stem, extension))
            if !stem.is_empty()
                && (1..=5).contains(&extension.len())
                && extension.chars().all(|ch| ch.is_ascii_alphanumeric()) =>
        {
            format!("{} file", extension.to_ascii_uppercase())
        }
        _ => "File".to_string(),
    }
}

#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod collection_tests;
#[cfg(test)]
mod limit_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use axum::http::{HeaderMap, HeaderValue};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    pub(super) async fn test_state(tmp: &std::path::Path) -> AppState {
        let data_dir = tmp.join("data");
        tokio::fs::create_dir_all(data_dir.join("files"))
            .await
            .unwrap();
        let db_path = data_dir.join("uploads.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&db_path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let config = test_config(data_dir);
        AppState {
            pool,
            upload_limiter: RateLimiter::new(config.upload_rate_per_min),
            lookup_limiter: RateLimiter::new(config.lookup_rate_per_min),
            config,
        }
    }

    pub(super) fn test_config(data_dir: PathBuf) -> AppConfig {
        AppConfig {
            data_dir,
            max_file_size: 1024 * 1024,
            default_expiry: Duration::from_secs(3600),
            min_expiry: Duration::from_secs(300),
            max_expiry: Duration::from_secs(86400),
            code_min_len: 6,
            code_max_len: 8,
            code_retries: 5,
            brand_title: "Test".to_string(),
            brand_description: "Test instance".to_string(),
            upload_token: None,
            max_total_storage: None,
            // Rate limiting is off in tests unless a test opts in
            upload_rate_per_min: 0,
            lookup_rate_per_min: 0,
            host: "0.0.0.0".to_string(),
            port: 3000,
            base_url: None,
            cleanup_interval: Duration::from_secs(3600),
            // Keep the test suite's stderr quiet
            access_log: false,
            trusted_proxies: Vec::new(),
        }
    }

    pub(super) fn test_app(state: AppState) -> Router {
        build_router(state)
    }

    #[test]
    fn parse_duration_valid() {
        assert_eq!(parse_duration("30m").unwrap().as_secs(), 1800);
        assert_eq!(parse_duration("1h").unwrap().as_secs(), 3600);
        assert_eq!(parse_duration("2d").unwrap().as_secs(), 172800);
    }

    #[test]
    fn parse_duration_invalid() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("12").is_err());
        assert!(parse_duration("xm").is_err());
        assert!(parse_duration("5w").is_err());
        assert!(parse_duration("1é").is_err());
        assert!(parse_duration("é").is_err());
        assert!(parse_duration("999999999999999999d").is_err());
    }

    #[test]
    fn clamp_expiry_bounds() {
        let mut config = test_config(PathBuf::from("./data"));
        config.max_file_size = 10;
        config.max_expiry = Duration::from_secs(3600);
        config.code_retries = 3;

        let (duration, warning) = clamp_expiry(Duration::from_secs(60), &config);
        assert_eq!(duration.as_secs(), 300);
        assert!(warning.is_some());

        let (duration, warning) = clamp_expiry(Duration::from_secs(7200), &config);
        assert_eq!(duration.as_secs(), 3600);
        assert!(warning.is_some());

        let (duration, warning) = clamp_expiry(Duration::from_secs(1800), &config);
        assert_eq!(duration.as_secs(), 1800);
        assert!(warning.is_none());
    }

    #[test]
    fn duration_short_format() {
        assert_eq!(duration_short(Duration::from_secs(60 * 5)), "5m");
        assert_eq!(duration_short(Duration::from_secs(60 * 60)), "1h");
        assert_eq!(duration_short(Duration::from_secs(60 * 60 * 24 * 2)), "2d");
    }

    #[test]
    fn random_code_charset_and_length() {
        let code = random_code(6);
        assert_eq!(code.len(), 6);
        assert!(
            code.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        );
        assert!(!code.contains('o'));
        assert!(!code.contains('0'));
    }

    #[test]
    fn random_code_is_uniform_over_alphabet() {
        // 1000 draws expected per character (sd ~31); digits used to come up
        // half as often as letters
        let code = random_code(CODE_ALPHABET.len() * 1000);
        let mut counts = HashMap::new();
        for ch in code.chars() {
            assert!(CODE_ALPHABET.contains(&(ch as u8)), "unexpected '{ch}'");
            *counts.entry(ch).or_insert(0) += 1;
        }
        assert_eq!(counts.len(), CODE_ALPHABET.len());
        for (ch, count) in counts {
            assert!((800..=1200).contains(&count), "'{ch}' drawn {count} times");
        }
    }

    #[tokio::test]
    async fn short_legacy_code_still_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        // Codes started at 3 characters before the minimum went to 6
        let file_path = tmp.path().join("data").join("files").join("ab3");
        tokio::fs::write(&file_path, b"old").await.unwrap();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, created_at, expires_at, delete_token) VALUES (?, ?, ?, ?, ?, ?, ?, '')",
        )
        .bind("ab3")
        .bind("old.txt")
        .bind(file_path.to_string_lossy().to_string())
        .bind(3i64)
        .bind("")
        .bind(now.to_rfc3339())
        .bind((now + ChronoDuration::hours(1)).to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();

        let response = test_app(state)
            .oneshot(
                Request::get("/raw/ab3/old.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"old");
    }

    #[test]
    fn upload_response_mode_defaults_to_json() {
        let headers = HeaderMap::new();
        let params = UploadQuery {
            expires: None,
            name: None,
            format: None,
            output: None,
            collection: None,
        };
        assert_eq!(
            upload_response_mode(&headers, &params),
            UploadResponseMode::Json
        );
    }

    #[test]
    fn upload_response_mode_accept_plain_text() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("text/plain"));
        let params = UploadQuery {
            expires: None,
            name: None,
            format: None,
            output: None,
            collection: None,
        };
        assert_eq!(
            upload_response_mode(&headers, &params),
            UploadResponseMode::Plain
        );
    }

    #[test]
    fn upload_response_mode_accept_plain_and_json_prefers_json() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/plain, application/json"),
        );
        let params = UploadQuery {
            expires: None,
            name: None,
            format: None,
            output: None,
            collection: None,
        };
        assert_eq!(
            upload_response_mode(&headers, &params),
            UploadResponseMode::Json
        );
    }

    #[test]
    fn upload_response_mode_output_plain_overrides_accept() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        let params = UploadQuery {
            expires: None,
            name: None,
            format: None,
            output: Some(" plain ".to_string()),
            collection: None,
        };
        assert_eq!(
            upload_response_mode(&headers, &params),
            UploadResponseMode::Plain
        );
    }

    #[test]
    fn upload_response_mode_format_json_overrides_accept() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("text/plain"));
        let params = UploadQuery {
            expires: None,
            name: None,
            format: Some("json".to_string()),
            output: None,
            collection: None,
        };
        assert_eq!(
            upload_response_mode(&headers, &params),
            UploadResponseMode::Json
        );
    }

    #[test]
    fn upload_page_file_input_not_required() {
        let config = test_config(PathBuf::from("./data"));
        let html = render_upload_page(&config, "https://example.com");
        assert!(
            !html.contains(r#"type="file" required"#) && !html.contains(r#"type="file"  required"#),
            "file input must not have the required attribute (breaks drag-and-drop)"
        );
        assert!(html.contains(r#"id="drop-zone""#));
        assert!(html.contains(r#"type="file""#));
    }

    #[tokio::test]
    async fn upload_page_returns_html() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let response = app
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("drop-zone"));
        assert!(html.contains("upload-form"));
        assert!(html.contains("CLI quickstart"));
        assert!(
            !html.contains("Raw downloads"),
            "Raw downloads docs section should be removed from the upload page"
        );
    }

    #[tokio::test]
    async fn upload_file_via_put() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let body = "hello world";
        let response = app
            .oneshot(
                Request::put("/?name=test.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["success"], true);
        assert_eq!(data["filename"], "test.txt");
        assert_eq!(data["size_bytes"], body.len());
        assert!(data["code"].as_str().unwrap().len() >= 3);
        let code = data["code"].as_str().unwrap();
        let page_url = data["download_page_url"].as_str().unwrap();
        let raw_url = data["raw_download_url"].as_str().unwrap();
        assert!(
            page_url.ends_with(&format!("/{code}")),
            "page url should be /<code> only, got {page_url}"
        );
        assert!(
            !page_url.contains("test.txt"),
            "page url should not contain the filename, got {page_url}"
        );
        assert!(raw_url.contains("/raw/"));
        assert!(
            raw_url.ends_with("/test.txt"),
            "raw url should keep the filename, got {raw_url}"
        );
        assert_eq!(
            data["sha256"],
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[tokio::test]
    async fn upload_plain_response_appends_sha256() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let body = "hello world";
        let response = app
            .oneshot(
                Request::put("/?name=plain.txt&output=plain")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let lines: Vec<&str> = text.trim_end().split('\n').collect();
        assert_eq!(
            lines.len(),
            3,
            "expected URL, sha256, and delete lines, got: {text:?}"
        );
        assert!(
            lines[0].starts_with("http") && !lines[0].contains("plain.txt"),
            "page URL line should be the bare /<code> form, got {:?}",
            lines[0]
        );
        assert_eq!(
            lines[1],
            "sha256:b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
        assert!(
            lines[2].starts_with("delete:http") && lines[2].contains("/delete/"),
            "third line should be the delete URL, got {:?}",
            lines[2]
        );
    }

    #[tokio::test]
    async fn download_page_shows_sha256() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let body = "hello world";
        let upload_resp = test_app(state.clone())
            .oneshot(
                Request::put("/?name=hashed.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = upload_resp.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let code = data["code"].as_str().unwrap();

        let page_resp = test_app(state)
            .oneshot(
                Request::get(format!("/{code}/hashed.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page_resp.status(), StatusCode::OK);
        let html_bytes = page_resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(html_bytes.to_vec()).unwrap();
        assert!(
            html.contains("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"),
            "download page should display the sha256 hex"
        );
        assert!(
            html.contains("SHA-256"),
            "download page should label the hash row"
        );
        assert!(
            html.contains(">Page<"),
            "download page should label the page URL row"
        );
        assert!(
            html.contains(">Raw<"),
            "download page should label the raw URL row"
        );
    }

    #[test]
    fn inline_text_accepts_utf8_and_rejects_binary() {
        assert_eq!(inline_text(b"hello"), Some("hello"));
        assert_eq!(inline_text("héllo".as_bytes()), Some("héllo"));
        assert_eq!(inline_text(b""), Some(""));
        assert_eq!(inline_text(b"a\0b"), None, "NUL byte means binary");
        assert_eq!(inline_text(&[0xff, 0xfe, 0xfd]), None, "invalid UTF-8");
    }

    // Uploads `body` as a file and returns the rendered download page HTML.
    async fn download_page_html(state: &AppState, name: &str, body: Vec<u8>) -> String {
        let len = body.len();
        let upload_resp = test_app(state.clone())
            .oneshot(
                Request::put(format!("/?name={name}"))
                    .header("content-length", len.to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upload_resp.status(), StatusCode::CREATED);
        let bytes = upload_resp.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let code = data["code"].as_str().unwrap();

        let page_resp = test_app(state.clone())
            .oneshot(
                Request::get(format!("/{code}/{name}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page_resp.status(), StatusCode::OK);
        let html_bytes = page_resp.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(html_bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn download_page_renders_text_inline() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let html = download_page_html(&state, "note.txt", b"hello inline world".to_vec()).await;
        assert!(
            html.contains("content-block"),
            "text upload should get a content block"
        );
        assert!(
            html.contains("hello inline world"),
            "the text should be shown inline"
        );
        assert!(
            html.contains("data-copy-from=\"#file-contents\""),
            "copy control present"
        );
    }

    #[tokio::test]
    async fn download_page_escapes_inline_text() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let html =
            download_page_html(&state, "xss.txt", b"<script>alert(1)</script>".to_vec()).await;
        // Assert the security property, not one particular entity spelling:
        // the escaper emits numeric entities (&#60;) rather than named ones.
        // Scoped to the injected payload, since the page has its own <script>
        // tags for qr.js and app.js.
        assert!(
            !html.contains("<script>alert(1)</script>"),
            "raw payload must never appear"
        );
        assert!(
            html.contains("alert(1)"),
            "the text itself should still be shown"
        );
        assert!(html.contains("content-block"), "rendered inline as text");
    }

    #[tokio::test]
    async fn download_page_no_inline_for_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let html = download_page_html(&state, "blob.bin", vec![0x00, 0x01, 0x02, 0xff]).await;
        assert!(
            !html.contains("content-block"),
            "binary upload must not render inline"
        );
    }

    #[tokio::test]
    async fn download_page_no_inline_over_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        // Raise the per-file cap so the oversized text upload itself is accepted
        state.config.max_file_size = INLINE_TEXT_LIMIT + 1024;
        let big = vec![b'a'; (INLINE_TEXT_LIMIT + 1) as usize];
        let html = download_page_html(&state, "big.txt", big).await;
        assert!(
            !html.contains("content-block"),
            "text over the cap must not render inline"
        );
    }

    fn sample_record(name: &str, size_bytes: u64) -> UploadRecord {
        UploadRecord {
            code: "abc".to_string(),
            original_filename: name.to_string(),
            size_bytes,
            sha256_hex: String::new(),
            crc32: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            delete_token: String::new(),
            collection: None,
        }
    }

    fn text_page(text: &str) -> String {
        named_text_page("t.txt", text)
    }

    fn named_text_page(name: &str, text: &str) -> String {
        let config = test_config(PathBuf::from("./data"));
        let record = sample_record(name, text.len() as u64);
        render_download_page(&record, "https://example.com", Some(text), None, &config)
    }

    // The grammar the preview's data-lang names. The highlighter must load
    // exactly when there is one, and Prism only ever in its worker.
    fn page_grammar(html: &str) -> Option<&str> {
        let preview_tag = html
            .split_once(r#"<pre id="file-contents""#)
            .map_or("", |(_, rest)| rest.split('>').next().unwrap());
        let language = preview_tag
            .split_once(r#"data-lang=""#)
            .map(|(_, rest)| rest.split('"').next().unwrap());
        assert_eq!(html.contains("/static/highlight.js?v="), language.is_some());
        assert!(
            !html.contains("prism.js"),
            "the page never runs Prism itself"
        );
        assert_eq!(
            html.matches("data-lang").count(),
            usize::from(language.is_some())
        );
        language
    }

    // The raw markup inside #file-contents.
    fn preview_markup(html: &str) -> &str {
        let pre = &html[html
            .find(r#"<pre id="file-contents""#)
            .expect("a text preview")..];
        &pre[pre.find('>').unwrap() + 1..pre.find("</pre>").unwrap()]
    }

    fn decode_entities(markup: &str) -> String {
        let mut text = String::new();
        let mut rest = markup;
        while let Some(amp) = rest.find('&') {
            text.push_str(&rest[..amp]);
            let semi = amp + rest[amp..].find(';').expect("an entity ends with ;");
            let decoded = match &rest[amp + 1..semi] {
                "lt" => '<',
                "gt" => '>',
                "amp" => '&',
                "quot" => '"',
                "apos" => '\'',
                numeric => numeric
                    .strip_prefix('#')
                    .and_then(|n| n.parse().ok())
                    .and_then(char::from_u32)
                    .expect("a known entity"),
            };
            text.push(decoded);
            rest = &rest[semi + 1..];
        }
        text.push_str(rest);
        text
    }

    // The preview's text as a browser parses it: a raw CR LF or lone CR read
    // as LF, span tags dropped, entities decoded, and the one newline the
    // parser drops straight after <pre>.
    fn preview_text(html: &str) -> String {
        let markup = preview_markup(html)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let markup = markup.strip_prefix('\n').unwrap_or(&markup);
        decode_entities(
            &markup
                .replace(r#"<span class="ln">"#, "")
                .replace("</span>", ""),
        )
    }

    #[test]
    fn text_preview_splits_lines_keeping_each_newline() {
        let long_line = "y".repeat(100_000);
        let cases: [(&str, &[&str]); 9] = [
            ("", &[]),
            ("one", &["one"]),
            ("one\n", &["one\n"]),
            ("one\n\n\n\nfive", &["one\n", "\n", "\n", "\n", "five"]),
            ("\n\n", &["\n", "\n"]),
            ("one\r\ntwo\r\n", &["one\r\n", "two\r\n"]),
            ("\tcol\tcol\n", &["\tcol\tcol\n"]),
            ("café\n東京\n🚀", &["café\n", "東京\n", "🚀"]),
            (&long_line, &[&long_line]),
        ];
        for (text, expected) in cases {
            let preview = TextPreview::new(text, "t.txt");
            assert_eq!(
                preview.line_count,
                expected.len(),
                "line count of {text:.20?}"
            );
            let lines = preview.lines.expect("short text is numbered");
            assert_eq!(lines, expected, "split of {text:.20?}");
            assert_eq!(
                lines.concat(),
                text,
                "the lines must concatenate back to the upload"
            );
        }
    }

    // Copy text reads #file-contents' textContent, so the rendered preview has
    // to parse back to exactly the upload.
    #[test]
    fn preview_reads_back_as_the_upload() {
        let long_line = format!("{}\n", "y".repeat(100_000));
        let cases = [
            "",
            "one line, no newline",
            "trailing newline\n",
            "\nstarts blank\n\n\n\nafter three blank lines\n",
            "crlf\r\nlines\r\n",
            "\r\nstarts with a blank crlf line\r\n\r\n",
            "lone\rcarriage\rreturns\r",
            "mixed\r\nendings\nin\rone\r\n",
            "\ttab\tseparated\n",
            "café, 東京, 🚀\n",
            &long_line,
            "<script>alert(\"x\")</script>\n&amp; 'quoted'\n",
        ];
        for text in cases {
            let html = text_page(text);
            assert_eq!(preview_text(&html), text, "round trip of {text:.30?}");
        }
    }

    #[test]
    fn carriage_returns_survive_with_the_line_count_unchanged() {
        let crlf = "one\r\ntwo\r\n\r\nfour\r\n";
        let html = text_page(crlf);
        assert!(
            !preview_markup(&html).contains('\r'),
            "a raw CR would be read as LF"
        );
        assert_eq!(preview_text(&html), crlf);
        assert_eq!(html.matches(r#"<span class="ln">"#).count(), 4);
        assert!(html.contains(">4 lines<"));

        let lone_cr = "classic\rmac\rtext";
        let html = text_page(lone_cr);
        assert_eq!(preview_text(&html), lone_cr);
        assert!(
            html.contains(">1 line<"),
            "only LF starts a line, as before"
        );

        let over_cap = "z\r\n".repeat(MAX_NUMBERED_LINES + 1);
        let html = text_page(&over_cap);
        assert!(
            !html.contains(r#"class="ln""#),
            "past the cap, one plain block"
        );
        assert!(!preview_markup(&html).contains('\r'));
        assert_eq!(preview_text(&html), over_cap);
        assert!(html.contains(&format!(">{} lines<", MAX_NUMBERED_LINES + 1)));
    }

    #[test]
    fn preview_escapes_markup_inside_each_line() {
        let line = "<script>alert(\"x\")</script> &amp; 'q'\n";
        let html = text_page(line);
        let span = preview_markup(&html)
            .strip_prefix(r#"<span class="ln">"#)
            .and_then(|rest| rest.strip_suffix("</span>"))
            .expect("one span for one line");
        assert!(
            !span.contains(['<', '>', '"', '\'']),
            "markup characters must be escaped in the span: {span}"
        );
        assert_eq!(
            decode_entities(span),
            line,
            "&amp; must not decode to a bare &"
        );
    }

    #[test]
    fn gutter_widens_with_the_last_line_number() {
        let cases = [
            (1, 1),
            (9, 1),
            (10, 2),
            (99, 2),
            (100, 3),
            (999, 3),
            (1_000, 4),
            (MAX_NUMBERED_LINES, 4),
        ];
        for (count, digits) in cases {
            let html = text_page(&"x\n".repeat(count));
            assert!(
                html.contains(&format!(r#"data-digits="{digits}""#)),
                "{count} lines need a {digits}-digit gutter"
            );
        }
    }

    #[test]
    fn preview_numbers_lines_up_to_the_cap_and_no_further() {
        let at_cap = "x\n".repeat(MAX_NUMBERED_LINES);
        let html = text_page(&at_cap);
        assert_eq!(
            html.matches(r#"<span class="ln">"#).count(),
            MAX_NUMBERED_LINES
        );
        assert_eq!(preview_text(&html), at_cap);

        let over = format!("\n{}", "x\n".repeat(MAX_NUMBERED_LINES));
        let html = text_page(&over);
        assert!(html.contains(">5001 lines<"), "the count is still exact");
        assert!(
            !html.contains(r#"class="ln""#),
            "no per-line spans past the cap"
        );
        assert!(!html.contains("data-digits"), "and no gutter");
        assert_eq!(
            preview_text(&html),
            over,
            "the text is complete, leading blank line included"
        );
    }

    #[test]
    fn download_page_states_the_line_count() {
        for (text, label) in [
            ("", "0 lines"),
            ("single", "1 line"),
            ("one\n\nthree\n", "3 lines"),
        ] {
            let html = text_page(text);
            assert!(
                html.contains(&format!(">{label}<")),
                "{text:?} reads {label}"
            );
            assert!(
                html.contains(&format!(">Show all {label}<")),
                "and Show all says so"
            );
        }
    }

    #[test]
    fn preview_names_a_grammar_only_for_a_known_language() {
        let code = "fn main() {}\n";
        assert_eq!(
            page_grammar(&named_text_page("main.rs", code)),
            Some("rust")
        );
        assert_eq!(
            page_grammar(&named_text_page("app.py", code)),
            Some("python")
        );
        assert_eq!(
            page_grammar(&named_text_page("Dockerfile", "FROM alpine\n")),
            Some("docker")
        );
        assert_eq!(page_grammar(&named_text_page("notes.txt", code)), None);
        assert_eq!(page_grammar(&named_text_page("README", code)), None);
        assert_eq!(page_grammar(&named_text_page("data.csv", "a,b\n")), None);
    }

    #[test]
    fn preview_names_no_grammar_past_the_highlight_caps() {
        let at_byte_cap = format!("{}\n", "x".repeat(highlight::MAX_BYTES - 1));
        assert_eq!(
            page_grammar(&named_text_page("big.rs", &at_byte_cap)),
            Some("rust")
        );
        let over_byte_cap = format!("{at_byte_cap}x");
        let html = named_text_page("big.rs", &over_byte_cap);
        assert_eq!(page_grammar(&html), None);
        assert_eq!(
            preview_text(&html),
            over_byte_cap,
            "still previewed, just not coloured"
        );

        let at_line_cap = "x\n".repeat(MAX_NUMBERED_LINES);
        assert_eq!(
            page_grammar(&named_text_page("long.rs", &at_line_cap)),
            Some("rust")
        );
        let over_line_cap = "x\n".repeat(MAX_NUMBERED_LINES + 1);
        assert_eq!(
            page_grammar(&named_text_page("long.rs", &over_line_cap)),
            None
        );
    }

    #[tokio::test]
    async fn only_a_text_preview_loads_the_highlighter() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        let code = download_page_html(&state, "main.rs", b"fn main() {}\n".to_vec()).await;
        assert_eq!(
            page_grammar(&code),
            Some("rust"),
            "through the real handler"
        );

        let binary = download_page_html(&state, "blob.rs", vec![0x00, 0x01, 0x02, 0xff]).await;
        assert_eq!(page_grammar(&binary), None);
        for (name, bytes, _) in media::tests::inline_samples() {
            let html = download_page_html(&state, &format!("{name}.rs"), bytes.to_vec()).await;
            assert_eq!(page_grammar(&html), None, "{name} named .rs is still media");
        }
        state.config.max_file_size = INLINE_TEXT_LIMIT + 1024;
        let big = vec![b'a'; (INLINE_TEXT_LIMIT + 1) as usize];
        let big = download_page_html(&state, "big.rs", big).await;
        assert!(!big.contains("content-block"), "too big to preview");
        assert_eq!(page_grammar(&big), None);
    }

    #[tokio::test]
    async fn share_details_fold_away_only_under_a_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        let text = download_page_html(&state, "note.txt", b"hello".to_vec()).await;
        assert!(
            text.contains(r#"<details class="share">"#),
            "closed under a text preview"
        );
        let copy_preview = r##"data-copy-from="#file-contents""##;
        assert!(text.contains(copy_preview));

        let binary = download_page_html(&state, "blob.bin", vec![0x00, 0x01]).await;
        assert!(
            binary.contains(r#"<details class="share" open>"#),
            "open with no preview"
        );
        assert!(
            !binary.contains(copy_preview),
            "nothing to copy from a binary file"
        );

        state.config.max_file_size = INLINE_TEXT_LIMIT + 1024;
        let big = vec![b'a'; (INLINE_TEXT_LIMIT + 1) as usize];
        let big = download_page_html(&state, "big.txt", big).await;
        assert!(!big.contains("content-block"), "too big to preview");
        assert!(
            big.contains(r#"<details class="share" open>"#),
            "so the share section is open"
        );
        assert!(!big.contains(copy_preview));
    }

    #[test]
    fn images_over_the_preview_cap_are_linked_not_loaded() {
        let config = test_config(PathBuf::from("./data"));
        let kind_of = |name: &str| {
            let samples = media::tests::inline_samples();
            let (_, bytes, _) = samples
                .into_iter()
                .find(|(sample, ..)| *sample == name)
                .unwrap();
            media::sniff(bytes)
        };
        let page = |name: &str, size: u64, kind| {
            render_download_page(
                &sample_record(name, size),
                "https://example.com",
                None,
                kind,
                &config,
            )
        };
        let open = r#"<a class="btn btn-secondary" href="/raw/abc/scan.pdf?inline=1" target="_blank" rel="noopener">Open in browser</a>"#;
        let note = "<p>Not previewed: images over 25 MB open in a new tab.</p>";
        for (size, previewed) in [
            (MAX_IMAGE_PREVIEW_BYTES, true),
            (MAX_IMAGE_PREVIEW_BYTES + 1, false),
        ] {
            let html = page("scan.pdf", size, kind_of("pixel.png"));
            assert_eq!(
                html.contains(r#"<img src="/raw/abc/scan.pdf?inline=1""#),
                previewed,
                "{size} bytes"
            );
            assert_eq!(html.contains(open), !previewed, "{size} bytes");
            assert_eq!(html.contains(note), !previewed, "{size} bytes");
            assert!(
                html.contains(r#"<span class="meta-fact">PNG image</span>"#),
                "{size} bytes"
            );
            assert!(
                html.contains("name says .pdf, but it is a PNG image."),
                "{size} bytes"
            );
            assert!(
                html.contains(r#"<details class="share">"#),
                "{size} bytes: folded either way"
            );
        }
        // Players fetch only metadata, so no size is too big for them
        for name in ["clip.mp4", "song.mp3"] {
            let html = page(name, MAX_IMAGE_PREVIEW_BYTES * 8, kind_of(name));
            assert!(html.contains(r#"controls preload="metadata""#), "{name}");
            assert!(
                !html.contains("Open in browser") && !html.contains("Not previewed"),
                "{name}"
            );
        }
    }

    #[test]
    fn download_page_shows_a_readable_upload_time() {
        let mut record = sample_record("when.txt", 5);
        record.created_at = "2026-01-05T09:07:30.123456789Z".parse().unwrap();
        let config = test_config(PathBuf::from("./data"));
        let html = render_download_page(&record, "https://example.com", None, None, &config);
        assert!(
            html.contains(r#"<time datetime="2026-01-05T09:07:30Z">5 Jan 2026, 09:07 UTC</time>"#),
            "machine-readable datetime with a readable UTC fallback"
        );
    }

    // A chunked upload as `curl -T -` sends it: no Content-Length header.
    fn piped_put(path: &str, chunks: &[&'static str]) -> Request<Body> {
        let chunks: Vec<Result<&'static str, std::io::Error>> =
            chunks.iter().copied().map(Ok).collect();
        Request::put(path)
            .body(Body::from_stream(futures_util::stream::iter(chunks)))
            .unwrap()
    }

    pub(super) fn stored_file_count(state: &AppState) -> usize {
        std::fs::read_dir(state.config.data_dir.join("files"))
            .unwrap()
            .count()
    }

    #[tokio::test]
    async fn piped_upload_without_content_length() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let response = test_app(state.clone())
            .oneshot(piped_put("/?name=piped.txt", &["piped ", "upload"]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["size_bytes"], 12);
        let code = data["code"].as_str().unwrap();

        // The size counted while streaming is what the raw download advertises
        let download_resp = test_app(state)
            .oneshot(
                Request::get(format!("/raw/{code}/piped.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            download_resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            "12"
        );
        let body = download_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body.as_ref(), b"piped upload");
    }

    #[tokio::test]
    async fn piped_upload_empty_body_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let response = test_app(state.clone())
            .oneshot(piped_put("/?name=empty.txt", &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["error"]["code"], "FILE_EMPTY");
        assert_eq!(
            stored_file_count(&state),
            0,
            "the empty file must be removed"
        );
    }

    #[tokio::test]
    async fn upload_empty_file_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let response = app
            .oneshot(
                Request::put("/?name=empty.txt")
                    .header("content-length", "0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["error"]["code"], "FILE_EMPTY");
    }

    #[tokio::test]
    async fn upload_file_too_large() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let response = app
            .oneshot(
                Request::put("/?name=big.bin")
                    .header("content-length", "99999999")
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn piped_upload_too_large_rejected_while_streaming() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.max_file_size = 8;

        let response = test_app(state.clone())
            .oneshot(piped_put("/?name=big.bin", &["12345", "67890"]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            stored_file_count(&state),
            0,
            "the partial file must be removed"
        );
    }

    #[tokio::test]
    async fn upload_and_download() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let content = "download me";
        let upload_resp = test_app(state.clone())
            .oneshot(
                Request::put("/?name=hello.txt")
                    .header("content-length", content.len().to_string())
                    .body(Body::from(content))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upload_resp.status(), StatusCode::CREATED);
        let bytes = upload_resp.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let code = data["code"].as_str().unwrap();

        let raw_path = format!("/raw/{}/hello.txt", code);
        let download_resp = test_app(state)
            .oneshot(Request::get(&raw_path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(download_resp.status(), StatusCode::OK);
        let body = download_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body.as_ref(), content.as_bytes());
    }

    // stored_path holds DATA_DIR as it was at upload time, so with the default
    // relative ./data a different working directory or a moved data dir made
    // every download 404. Reads, deletes and cleanup derive the path instead.
    #[tokio::test]
    async fn uploads_are_found_wherever_stored_path_points() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, token) = upload_for_delete(&state).await; // "delete me"
        sqlx::query("UPDATE uploads SET stored_path = 'old-cwd/data/files/gone' WHERE code = ?")
            .bind(&code)
            .execute(&state.pool)
            .await
            .unwrap();

        let response = test_app(state.clone())
            .oneshot(
                Request::get(format!("/raw/{code}/victim.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"delete me");

        // The download page reads the same file to show its text inline
        let response = test_app(state.clone())
            .oneshot(
                Request::get(format!("/{code}/victim.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert!(
            String::from_utf8_lossy(&bytes).contains(r#"<span class="ln">delete me</span></pre>"#)
        );

        let response = test_app(state.clone())
            .oneshot(
                Request::delete(format!("/{code}?token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!upload_file_path(&state.config, &code).exists());
    }

    #[tokio::test]
    async fn raw_download_has_content_length() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let content = "download me"; // 11 bytes
        let upload_resp = test_app(state.clone())
            .oneshot(
                Request::put("/?name=sized.txt")
                    .header("content-length", content.len().to_string())
                    .body(Body::from(content))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = upload_resp.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let code = data["code"].as_str().unwrap();

        let download_resp = test_app(state)
            .oneshot(
                Request::get(format!("/raw/{code}/sized.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(download_resp.status(), StatusCode::OK);
        assert_eq!(
            download_resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            &content.len().to_string()
        );
        let body = download_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body.as_ref(), content.as_bytes());
    }

    pub(super) fn raw_request(
        code: &str,
        method: Method,
        headers: &[(header::HeaderName, &str)],
    ) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/raw/{code}/victim.txt"));
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        request.body(Body::empty()).unwrap()
    }

    // Large archives over slow links must resume (curl -C -, a browser's
    // resume) rather than start again from byte zero.
    #[tokio::test]
    async fn raw_download_serves_a_byte_range() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await; // "delete me"

        let response = test_app(state)
            .oneshot(raw_request(
                &code,
                Method::GET,
                &[(header::RANGE, "bytes=7-")],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_RANGE], "bytes 7-8/9");
        assert_eq!(headers[header::CONTENT_LENGTH], "2");
        assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
        // A partial response keeps the full download's headers
        assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
        assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=0");
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .starts_with("attachment;")
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"me");
    }

    // A resume validated against another file (a code reissued after expiry)
    // must get the whole current file, not its tail.
    #[tokio::test]
    async fn raw_download_honours_if_range() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await;

        let full = test_app(state.clone())
            .oneshot(raw_request(&code, Method::GET, &[]))
            .await
            .unwrap();
        for validator in [header::ETAG, header::LAST_MODIFIED] {
            let current = full.headers()[&validator].to_str().unwrap();
            let response = test_app(state.clone())
                .oneshot(raw_request(
                    &code,
                    Method::GET,
                    &[(header::RANGE, "bytes=7-"), (header::IF_RANGE, current)],
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::PARTIAL_CONTENT,
                "{validator}"
            );
        }

        let response = test_app(state)
            .oneshot(raw_request(
                &code,
                Method::GET,
                &[
                    (header::RANGE, "bytes=7-"),
                    (header::IF_RANGE, "\"another-file\""),
                ],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::CONTENT_RANGE).is_none());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"delete me");
    }

    // HEAD lets a client learn the size and range support before fetching
    #[tokio::test]
    async fn raw_download_answers_head_without_a_body() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await;

        let response = test_app(state)
            .oneshot(raw_request(&code, Method::HEAD, &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "9");
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(body.is_empty());
    }

    // The expiry check runs before the file is opened, ranged or not
    #[tokio::test]
    async fn raw_download_of_an_expired_upload_is_gone_even_for_a_range() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await;
        sqlx::query("UPDATE uploads SET expires_at = ? WHERE code = ?")
            .bind((Utc::now() - ChronoDuration::minutes(1)).to_rfc3339())
            .bind(&code)
            .execute(&state.pool)
            .await
            .unwrap();

        let response = test_app(state)
            .oneshot(raw_request(
                &code,
                Method::GET,
                &[(header::RANGE, "bytes=7-")],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GONE);
    }

    // A row whose file is gone stays a plain 404, as before ServeFile
    #[tokio::test]
    async fn raw_download_of_a_missing_file_is_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await;
        std::fs::remove_file(state.config.data_dir.join("files").join(&code)).unwrap();

        let response = test_app(state)
            .oneshot(raw_request(&code, Method::GET, &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"Not found.");
    }

    // filename= used to carry the percent-encoded name, so curl -OJ and some
    // browsers saved my%20report.pdf. The name is user input, so nothing in
    // it may end the quoted string or the header line.
    #[test]
    fn content_disposition_has_an_ascii_fallback_and_the_exact_name() {
        assert_eq!(
            content_disposition("attachment", "my report.pdf"),
            "attachment; filename=\"my report.pdf\"; filename*=UTF-8''my%20report.pdf"
        );
        assert_eq!(
            content_disposition("attachment", "a\"b\\c%d/é\r\n.txt"),
            "attachment; filename=\"a_b_c_d____.txt\"; \
             filename*=UTF-8''a%22b%5Cc%25d%2F%C3%A9%0D%0A.txt"
        );
    }

    #[test]
    fn clean_filename_drops_bidi_and_control_characters_and_nothing_else() {
        assert_eq!(clean_filename("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
        let dropped = [
            '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', '\u{2066}', '\u{2067}',
            '\u{2068}', '\u{2069}', '\u{200E}', '\u{200F}', '\u{061C}', '\0', '\t', '\n', '\r',
            '\u{1B}', '\u{7F}', '\u{80}', '\u{85}', '\u{9F}',
        ];
        for ch in dropped {
            assert_eq!(clean_filename(&format!("a{ch}b.txt")), "ab.txt", "{ch:?}");
        }
        assert_eq!(
            clean_filename(&String::from_iter(dropped)),
            "file",
            "only control characters"
        );
        assert_eq!(clean_filename(""), "file");
        assert_eq!(clean_filename(" \u{202E} "), "file");
        assert_eq!(clean_filename("\t report.pdf \n"), "report.pdf");
        // Joiners and non-Latin scripts are part of real names
        for kept in [
            "résumé final (2).pdf",
            "東京.png",
            "family 👨\u{200D}👩\u{200D}👧.jpg",
            "می\u{200C}خواهم.txt",
            "ملف.pdf",
        ] {
            assert_eq!(clean_filename(kept), kept);
        }
    }

    #[tokio::test]
    async fn upload_with_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let body = "data";
        let response = app
            .oneshot(
                Request::put("/?name=f.txt&expires=30m")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["success"], true);
        assert!(data["expires_in_seconds"].as_i64().unwrap() <= 1800);
        assert!(data["expires_in_seconds"].as_i64().unwrap() > 1700);
    }

    #[tokio::test]
    async fn upload_rejects_non_ascii_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let response = app
            .oneshot(
                Request::put("/?expires=1%C3%A9")
                    .header("content-length", "4")
                    .body(Body::from("data"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn upload_plain_text_response() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let body = "data";
        let response = app
            .oneshot(
                Request::put("/?name=f.txt")
                    .header("content-length", body.len().to_string())
                    .header("accept", "text/plain")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            !text.contains("/f.txt"),
            "page url in plain response should not contain filename, got {text:?}"
        );
        let first_line = text.lines().next().unwrap();
        assert!(
            first_line.starts_with("http"),
            "first line should be the page URL, got {first_line:?}"
        );
        assert!(text.ends_with('\n'));
        assert!(!text.contains('{'));
    }

    #[tokio::test]
    async fn upload_named_route() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let body = "named";
        let response = app
            .oneshot(
                Request::put("/myfile.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["filename"], "myfile.txt");
    }

    #[test]
    fn constant_time_eq_basic() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secres"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    fn put_request(token: Option<&str>) -> Request<Body> {
        let body = "hello";
        let mut builder =
            Request::put("/?name=auth.txt").header("content-length", body.len().to_string());
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder.body(Body::from(body)).unwrap()
    }

    #[tokio::test]
    async fn upload_401_without_token_when_auth_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());
        let app = test_app(state);

        let response = app.oneshot(put_request(None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["error"]["code"], "UNAUTHORIZED");
    }

    #[tokio::test]
    async fn upload_401_with_wrong_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());
        let app = test_app(state);

        let response = app.oneshot(put_request(Some("wrong"))).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn upload_succeeds_with_valid_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());
        let app = test_app(state.clone());

        let response = app.oneshot(put_request(Some("s3cret"))).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let code = data["code"].as_str().unwrap();

        // Downloads stay public: no Authorization header needed
        let raw_path = format!("/raw/{code}/auth.txt");
        let download_resp = test_app(state)
            .oneshot(Request::get(&raw_path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(download_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn upload_succeeds_with_x_upload_token_header() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());
        let app = test_app(state);

        let body = "hello";
        let response = app
            .oneshot(
                Request::put("/?name=auth.txt")
                    .header("content-length", body.len().to_string())
                    .header("x-upload-token", "s3cret")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn upload_401_with_wrong_x_upload_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());
        let app = test_app(state);

        let body = "hello";
        let response = app
            .oneshot(
                Request::put("/?name=auth.txt")
                    .header("content-length", body.len().to_string())
                    .header("x-upload-token", "wrong")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn upload_open_when_token_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let response = app.oneshot(put_request(None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    pub(super) async fn upload_for_delete(state: &AppState) -> (String, String) {
        let body = "delete me";
        let response = test_app(state.clone())
            .oneshot(
                Request::put("/?name=victim.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (
            data["code"].as_str().unwrap().to_string(),
            data["delete_token"].as_str().unwrap().to_string(),
        )
    }

    #[tokio::test]
    async fn upload_response_includes_delete_url() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let body = "hello";
        let response = test_app(state)
            .oneshot(
                Request::put("/?name=f.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let token = data["delete_token"].as_str().unwrap();
        assert_eq!(token.len(), 32);
        let delete_url = data["delete_url"].as_str().unwrap();
        let code = data["code"].as_str().unwrap();
        assert!(delete_url.contains(&format!("/delete/{code}?token={token}")));
    }

    #[tokio::test]
    async fn delete_with_valid_token_removes_file_and_row() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, token) = upload_for_delete(&state).await;

        let file_path = state.config.data_dir.join("files").join(&code);
        assert!(file_path.exists(), "file should exist before delete");

        let response = test_app(state.clone())
            .oneshot(
                Request::delete(format!("/{code}?token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!file_path.exists(), "file should be gone after delete");

        let response = test_app(state)
            .oneshot(
                Request::get(format!("/{code}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_with_wrong_token_forbidden() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _token) = upload_for_delete(&state).await;

        let response = test_app(state.clone())
            .oneshot(
                Request::delete(format!("/{code}?token=wrongwrongwrongwrongwrongwrong12"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // File is still downloadable
        let response = test_app(state)
            .oneshot(
                Request::get(format!("/raw/{code}/victim.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn delete_without_token_forbidden() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _token) = upload_for_delete(&state).await;

        let response = test_app(state)
            .oneshot(
                Request::delete(format!("/{code}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn delete_twice_returns_404() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, token) = upload_for_delete(&state).await;

        for expected in [StatusCode::OK, StatusCode::NOT_FOUND] {
            let response = test_app(state.clone())
                .oneshot(
                    Request::delete(format!("/{code}?token={token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn delete_rejected_for_legacy_empty_token() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        // Simulate a row created before the delete_token migration
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, created_at, expires_at, delete_token) VALUES (?, ?, ?, ?, ?, ?, ?, '')",
        )
        .bind("legacy")
        .bind("old.txt")
        .bind("/tmp/none")
        .bind(4i64)
        .bind("")
        .bind(now.to_rfc3339())
        .bind((now + ChronoDuration::hours(1)).to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();

        for token_query in ["", "?token="] {
            let response = test_app(state.clone())
                .oneshot(
                    Request::delete(format!("/legacy{token_query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "empty stored token must never match"
            );
        }
    }

    #[tokio::test]
    async fn delete_confirm_page_renders() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, token) = upload_for_delete(&state).await;

        let response = test_app(state)
            .oneshot(
                Request::get(format!("/delete/{code}?token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("victim.txt"));
        assert!(html.contains(&format!(r#"action="/delete/{code}""#)));
        assert!(html.contains(r#"name="token""#));
    }

    #[tokio::test]
    async fn delete_confirm_page_wrong_token_forbidden() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _token) = upload_for_delete(&state).await;

        let response = test_app(state)
            .oneshot(
                Request::get(format!("/delete/{code}?token=nope"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn delete_form_post_deletes() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, token) = upload_for_delete(&state).await;

        let response = test_app(state.clone())
            .oneshot(
                Request::post(format!("/delete/{code}"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("token={token}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains("File deleted."));

        let response = test_app(state)
            .oneshot(
                Request::get(format!("/{code}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_url_works_with_delete_method_but_not_get() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, token) = upload_for_delete(&state).await;
        let delete_url = format!("/delete/{code}?token={token}");
        let file_path = state.config.data_dir.join("files").join(&code);

        let response = test_app(state.clone())
            .oneshot(Request::get(&delete_url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(file_path.exists(), "GET must never delete");

        for expected in [StatusCode::OK, StatusCode::NOT_FOUND] {
            let response = test_app(state.clone())
                .oneshot(Request::delete(&delete_url).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        assert!(!file_path.exists(), "file should be gone after DELETE");
    }

    fn admin_post(path: &str, token: &str) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("token={token}")))
            .unwrap()
    }

    #[tokio::test]
    async fn admin_404_when_token_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;

        let response = test_app(state.clone())
            .oneshot(Request::get("/admin").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = test_app(state.clone())
            .oneshot(admin_post("/admin", "anything"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = test_app(state)
            .oneshot(admin_post("/admin/delete/abc", "anything"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_get_renders_login_form() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());

        let response = test_app(state)
            .oneshot(Request::get("/admin").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains(r#"type="password""#));
        assert!(html.contains(r#"action="/admin""#));
        assert!(
            !html.contains("s3cret"),
            "token must never be rendered unprompted"
        );
    }

    #[tokio::test]
    async fn admin_post_wrong_token_403() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());

        let response = test_app(state)
            .oneshot(admin_post("/admin", "wrong"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn admin_post_valid_token_lists_uploads() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = None;
        let (code_a, _) = upload_for_delete(&state).await;
        state.config.upload_token = Some("s3cret".to_string());

        let response = test_app(state)
            .oneshot(admin_post("/admin", "s3cret"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store",
            "token-bearing page must not be cached"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.contains(&format!(r#"<a href="/{code_a}">"#)));
        assert!(html.contains("victim.txt"));
        assert!(html.contains(&format!(r#"action="/admin/delete/{code_a}""#)));
    }

    // The static dir is served wholesale, so anything dropped in it ships to
    // production and is publicly fetchable. Test code must not live there.
    #[tokio::test]
    async fn static_dir_serves_no_test_code() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let response = app
            .oneshot(
                Request::get("/static/app.test.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "the JS unit test must not be reachable over HTTP"
        );
    }

    #[tokio::test]
    async fn static_dir_still_serves_page_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let response = app
            .oneshot(Request::get("/static/app.css").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn static_assets_are_cacheable_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let response = app
            .oneshot(Request::get("/static/app.js").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            STATIC_CACHE_CONTROL,
            "versioned assets must be cacheable, or every page view refetches them"
        );
    }

    #[tokio::test]
    async fn pages_are_never_cacheable() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let response = app
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store",
            "pages carry expiry countdowns and tokens"
        );
    }

    // The blanket outer layer must not clobber the routes that set their own
    // Cache-Control, or raw downloads become uncacheable-by-accident.
    #[tokio::test]
    async fn raw_download_keeps_its_own_cache_control() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await;

        let response = test_app(state)
            .oneshot(
                Request::get(format!("/raw/{code}/victim.txt"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, max-age=0"
        );
    }

    // One version for every asset, so a page can never mix a fresh
    // stylesheet with a stale script.
    #[tokio::test]
    async fn every_asset_url_shares_one_version() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let html = render_upload_page(&state.config, "https://example.com");

        let versions: std::collections::HashSet<&str> = html
            .split("/static/")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .filter_map(|url| url.split("?v=").nth(1))
            .collect();
        assert_eq!(versions.len(), 1, "asset URLs drifted apart: {versions:?}");
        let version = versions.into_iter().next().unwrap();
        assert_eq!(version, asset_version());
        assert!(!version.is_empty(), "assets must carry a version");
    }

    async fn get_from(app: &Router, uri: &str) -> (StatusCode, HeaderMap, axum::body::Bytes) {
        let response = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header(header::ACCEPT, "text/html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes(),
        )
    }

    // Width and height from a PNG's IHDR chunk
    fn png_size(bytes: &[u8]) -> String {
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
        let be = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        format!("{}x{}", be(16), be(20))
    }

    #[tokio::test]
    async fn the_web_manifest_makes_an_installable_share_target() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let (status, headers, body) = get_from(&app, "/manifest.webmanifest").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/manifest+json");
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        let manifest: serde_json::Value = serde_json::from_slice(&body).expect("manifest is JSON");

        for (field, value) in [
            ("id", "/"),
            ("name", "Test"),
            ("short_name", "Test"),
            ("start_url", "/"),
            ("scope", "/"),
            ("display", "standalone"),
            ("theme_color", "#f4f4f2"),
            ("background_color", "#f4f4f2"),
        ] {
            assert_eq!(manifest[field], value, "{field}");
        }

        let share = &manifest["share_target"];
        assert_eq!(share["action"], "/share");
        assert_eq!(share["method"], "POST");
        assert_eq!(share["enctype"], "multipart/form-data");
        assert_eq!(
            share["params"]["files"],
            json!([{ "name": "files", "accept": ["*/*"] }])
        );
        for field in ["title", "text", "url"] {
            assert_eq!(share["params"][field], field);
        }

        // Chrome installs only with a 192 px and a 512 px icon; Android wants
        // a maskable one too, or it shrinks the icon onto a white disc
        let mut icons = HashSet::new();
        for icon in manifest["icons"].as_array().unwrap() {
            let src = icon["src"].as_str().unwrap();
            assert!(
                src.ends_with(&format!("?v={}", asset_version())),
                "{src} is unversioned"
            );
            let (status, headers, png) = get_from(&app, src).await;
            assert_eq!(status, StatusCode::OK, "{src}");
            assert_eq!(headers[header::CONTENT_TYPE], "image/png", "{src}");
            assert_eq!(icon["type"], "image/png", "{src}");
            assert_eq!(icon["sizes"], png_size(&png), "{src}");
            icons.insert(format!(
                "{} {}",
                icon["sizes"].as_str().unwrap(),
                icon["purpose"].as_str().unwrap()
            ));
        }
        for wanted in ["192x192 any", "512x512 any", "512x512 maskable"] {
            assert!(icons.contains(wanted), "no {wanted} icon in {icons:?}");
        }
    }

    #[test]
    fn the_app_installs_under_the_brand_title() {
        let mut config = test_config(PathBuf::from("./data"));
        config.brand_title = "My Share".to_string();
        let manifest = web_manifest_json(&config);
        assert_eq!(manifest["name"], "My Share");
        assert_eq!(manifest["short_name"], "My Share");
    }

    #[tokio::test]
    async fn every_page_links_the_manifest_and_a_home_screen_icon() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        for uri in ["/", "/nope42"] {
            let (_, _, body) = get_from(&app, uri).await;
            let html = String::from_utf8(body.to_vec()).unwrap();
            assert!(
                html.contains(r#"<link rel="manifest" href="/manifest.webmanifest" crossorigin="use-credentials">"#),
                "{uri} does not link the manifest"
            );
            let touch_icon = format!(
                r#"<link rel="apple-touch-icon" href="/static/apple-touch-icon.png?v={}">"#,
                asset_version()
            );
            assert!(html.contains(&touch_icon), "{uri} has no apple-touch-icon");
        }
        let (status, headers, png) = get_from(&app, "/static/apple-touch-icon.png").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "image/png");
        assert_eq!(png_size(&png), "180x180");
    }

    // A worker controls only the paths below its own URL, and a year-long
    // cache would keep users on an old one
    #[tokio::test]
    async fn the_service_worker_is_served_from_the_root_and_revalidated() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        let (status, headers, body) = get_from(&app, "/sw.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert_eq!(body, std::fs::read("src/sw.js").unwrap());
        let (status, _, _) = get_from(&app, "/static/sw.js").await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "one copy of the worker, at the root"
        );
    }

    #[tokio::test]
    async fn a_share_no_worker_caught_lands_on_the_upload_page_with_a_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let files_dir = state.config.data_dir.join("files");
        let app = test_app(state);

        let body = "--x\r\nContent-Disposition: form-data; name=\"files\"; filename=\"a.jpg\"\r\n\
                    Content-Type: image/jpeg\r\n\r\nnot really a jpeg\r\n--x--\r\n";
        let response = app
            .oneshot(
                Request::post("/share")
                    .header(header::CONTENT_TYPE, "multipart/form-data; boundary=x")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/?shared=unavailable");
        assert_eq!(
            std::fs::read_dir(files_dir).unwrap().count(),
            0,
            "a share must never upload by itself"
        );
    }

    // Over a real connection, as a browser sends it: a body 64 times the
    // upload limit must still be read to the end and answered with the redirect
    #[tokio::test]
    async fn a_share_over_the_upload_limit_still_gets_its_redirect() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let size = 64 * state.config.max_file_size as usize;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, test_app(state)).await });

        let exchange = async {
            let mut stream = tokio::net::TcpStream::connect(addr).await?;
            let head = format!(
                "POST /share HTTP/1.1\r\nHost: test\r\n\
                 Content-Type: multipart/form-data; boundary=x\r\nContent-Length: {size}\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).await?;
            let chunk = vec![0; 64 * 1024];
            for _ in 0..size / chunk.len() {
                stream.write_all(&chunk).await?;
            }
            let mut reply = Vec::new();
            while !reply.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut buf = [0; 1024];
                let read = stream.read(&mut buf).await?;
                if read == 0 {
                    break;
                }
                reply.extend_from_slice(&buf[..read]);
            }
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&reply).to_ascii_lowercase())
        };
        let reply = tokio::time::timeout(Duration::from_secs(30), exchange)
            .await
            .expect("the server reads the whole body")
            .expect("the server keeps the connection up");
        assert!(reply.starts_with("http/1.1 303"), "{reply}");
        assert!(reply.contains("location: /?shared=unavailable"), "{reply}");
    }

    #[tokio::test]
    async fn a_share_body_that_stops_arriving_is_given_up_on() {
        let stalled = futures_util::stream::once(async {
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"part"))
        })
        .chain(futures_util::stream::pending());
        tokio::time::timeout(
            Duration::from_secs(5),
            discard_body(
                Body::from_stream(stalled),
                u64::MAX,
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("gives up once the sender goes quiet");
    }

    #[tokio::test]
    async fn opening_share_directly_goes_to_the_upload_page() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);
        let (status, headers, _) = get_from(&app, "/share").await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers[header::LOCATION], "/");
    }

    // #17 serves only /static/{name}, from a table of these files: a nested
    // file would 404 there, and an unlisted one ships without being linked
    #[test]
    fn static_holds_exactly_the_assets_pages_link_to() {
        let mut files: Vec<String> = std::fs::read_dir("static")
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        let mut assets: Vec<String> = STATIC_ASSETS.iter().map(|name| name.to_string()).collect();
        assets.sort();
        assert_eq!(files, assets);
    }

    // The new fixed paths shadow /{code}, whose PUT uploads under that name
    #[tokio::test]
    async fn uploads_named_like_the_app_routes_still_work() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(test_state(tmp.path()).await);

        for name in ["manifest.webmanifest", "sw.js", "share", "collections"] {
            let response = app
                .clone()
                .oneshot(
                    Request::put(format!("/{name}"))
                        .body(Body::from("hello"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CREATED, "PUT /{name}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(reply["filename"], name);
        }
    }

    // render_upload_page passed a description to a template that had no slot
    // for it, so the documented tagline silently never rendered.
    #[test]
    fn upload_page_shows_the_brand_description() {
        let mut config = test_config(PathBuf::from("./data"));
        config.brand_description = "Fast, friendly file drops.".to_string();
        let html = render_upload_page(&config, "https://example.com");
        assert!(
            html.contains("Fast, friendly file drops."),
            "BRAND_DESCRIPTION must appear on the landing page"
        );
    }

    // Returns the markup between <header class="hero"> and </header>.
    fn hero_of(html: &str) -> String {
        let start = html
            .find(r#"<header class="hero">"#)
            .expect("every page has a hero");
        let end = html[start..].find("</header>").expect("hero must close") + start;
        html[start..end].to_string()
    }

    // BRAND_DESCRIPTION is optional. Unset, it must leave no trace: no element,
    // empty or otherwise. The layout half of this — that no space is reserved
    // either — is asserted in tests/e2e/no-description.spec.ts, which needs a
    // real browser to measure.
    #[test]
    fn upload_page_omits_the_description_when_unset() {
        let mut config = test_config(PathBuf::from("./data"));
        config.brand_description = String::new();
        let hero = hero_of(&render_upload_page(&config, "https://example.com"));
        assert!(
            !hero.contains("<p"),
            "an unset description must not emit a paragraph at all, got: {hero}"
        );
    }

    #[tokio::test]
    async fn download_page_omits_the_description_when_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.brand_description = String::new();
        let record = UploadRecord {
            code: "abc".to_string(),
            original_filename: "quiet.txt".to_string(),
            size_bytes: 12,
            sha256_hex: String::new(),
            crc32: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            delete_token: String::new(),
            collection: None,
        };
        let hero = hero_of(&render_download_page(
            &record,
            "https://example.com",
            None,
            None,
            &state.config,
        ));
        assert!(
            !hero.contains("<p"),
            "the download hero must not emit a paragraph either, got: {hero}"
        );
    }

    // The whole point of the space fix: nothing about the heading's own box
    // should depend on whether a description follows it.
    #[test]
    fn the_heading_carries_no_bottom_margin() {
        let css = std::fs::read_to_string("static/app.css").unwrap();
        let hero_rule = css
            .split(".hero h1 {")
            .nth(1)
            .expect(".hero h1 rule must exist")
            .split('}')
            .next()
            .unwrap()
            .to_string();
        assert!(
            hero_rule.contains("margin: 0;"),
            "a bottom margin here would reserve space for an absent description: {hero_rule}"
        );
        let hero_container = css
            .split("\n  .hero {")
            .nth(1)
            .expect(".hero rule must exist")
            .split('}')
            .next()
            .unwrap()
            .to_string();
        assert!(
            hero_container.contains("gap:"),
            "spacing between hero children must come from a gap: {hero_container}"
        );
    }

    #[test]
    fn every_page_carries_a_favicon_and_theme_colour() {
        let config = test_config(PathBuf::from("./data"));
        let html = render_upload_page(&config, "https://example.com");
        // Without a favicon link, /favicon.ico falls through to the {code}
        // route and renders the 404 page.
        assert!(html.contains(r#"rel="icon""#), "needs a favicon");
        assert!(
            html.contains("prefers-color-scheme: light")
                && html.contains("prefers-color-scheme: dark"),
            "needs a theme-color for both schemes"
        );
    }

    #[tokio::test]
    async fn download_page_has_link_preview_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let record = UploadRecord {
            code: "abc".to_string(),
            original_filename: "report.pdf".to_string(),
            size_bytes: 2048,
            sha256_hex: String::new(),
            crc32: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + ChronoDuration::hours(3),
            delete_token: String::new(),
            collection: None,
        };
        let html = render_download_page(&record, "https://example.com", None, None, &state.config);
        assert!(html.contains(r#"property="og:title""#));
        assert!(html.contains(r#"property="og:url""#));
        assert!(html.contains(r#"name="description""#));
        assert!(html.contains("report.pdf"));
    }

    // og:* values ride in attributes, so a quote in a filename would otherwise
    // end the attribute early.
    #[tokio::test]
    async fn link_preview_metadata_escapes_the_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let record = UploadRecord {
            code: "abc".to_string(),
            original_filename: r#"a" onmouseover="x"#.to_string(),
            size_bytes: 10,
            sha256_hex: String::new(),
            crc32: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            delete_token: String::new(),
            collection: None,
        };
        let html = render_download_page(&record, "https://example.com", None, None, &state.config);
        assert!(
            !html.contains(r#"onmouseover="x""#),
            "a bare quote must not break out of the content attribute"
        );
    }

    #[test]
    fn every_page_links_home() {
        let config = test_config(PathBuf::from("./data"));
        let html = render_upload_page(&config, "https://example.com");
        assert!(
            html.contains(r#"class="home-link" href="/""#),
            "the download and admin pages need a way back to the form"
        );
    }

    #[test]
    fn asset_version_tracks_asset_contents() {
        // Same inputs, same value: the version is a pure function of the
        // bytes, not a per-boot random or a hand-maintained counter.
        assert_eq!(asset_version(), asset_version());
        assert_eq!(asset_version().len(), 12);
        assert!(asset_version().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn admin_list_excludes_expired_uploads() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());

        let now = Utc::now();
        sqlx::query(
            "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, created_at, expires_at, delete_token) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("gone1")
        .bind("expired.txt")
        .bind("/tmp/none")
        .bind(4i64)
        .bind("")
        .bind((now - ChronoDuration::hours(2)).to_rfc3339())
        .bind((now - ChronoDuration::hours(1)).to_rfc3339())
        .bind("tok")
        .execute(&state.pool)
        .await
        .unwrap();

        let response = test_app(state)
            .oneshot(admin_post("/admin", "s3cret"))
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!html.contains("expired.txt"));
        assert!(html.contains("No active uploads."));
    }

    #[tokio::test]
    async fn admin_list_escapes_filenames() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;

        let body = "x";
        let response = test_app(state.clone())
            .oneshot(
                Request::put("/?name=%3Cimg%20src%3Dx%3E.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        state.config.upload_token = Some("s3cret".to_string());
        let response = test_app(state)
            .oneshot(admin_post("/admin", "s3cret"))
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        // The escaper emits numeric entities, so assert the security property
        // rather than a particular entity spelling.
        assert!(
            !html.contains("<img src=x>"),
            "raw markup must never appear"
        );
        assert!(
            html.contains("img src=x") && html.contains(".txt"),
            "the filename text should still be visible: {html}"
        );
    }

    // The admin token used to be interpolated per row; it now lives once on
    // the template and is echoed into each row's form by the loop.
    #[tokio::test]
    async fn admin_list_gives_every_row_a_token_bearing_delete_form() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = None;
        let (code_a, _) = upload_for_delete(&state).await;
        let (code_b, _) = upload_for_delete(&state).await;
        state.config.upload_token = Some("s3cret".to_string());

        let response = test_app(state)
            .oneshot(admin_post("/admin", "s3cret"))
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();

        for code in [&code_a, &code_b] {
            assert!(
                html.contains(&format!(r#"action="/admin/delete/{code}""#)),
                "row {code} needs its own delete form"
            );
        }
        assert_eq!(
            html.matches(r#"name="token" value="s3cret""#).count(),
            2,
            "each row's form must carry the admin token"
        );
    }

    #[tokio::test]
    async fn admin_delete_bypasses_per_file_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        let (code, _file_token) = upload_for_delete(&state).await;
        state.config.upload_token = Some("s3cret".to_string());

        let file_path = state.config.data_dir.join("files").join(&code);
        assert!(file_path.exists());

        let response = test_app(state.clone())
            .oneshot(admin_post(&format!("/admin/delete/{code}"), "s3cret"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            html.contains("No active uploads."),
            "table should be re-rendered"
        );
        assert!(!file_path.exists(), "file should be gone");

        let response = test_app(state)
            .oneshot(
                Request::get(format!("/{code}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_delete_works_on_legacy_row_without_file_token() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());

        let file_path = tmp.path().join("data").join("files").join("legacy");
        tokio::fs::write(&file_path, b"old").await.unwrap();
        let now = Utc::now();
        sqlx::query(
            "INSERT INTO uploads (code, original_filename, stored_path, size_bytes, sha256_hex, created_at, expires_at, delete_token) VALUES (?, ?, ?, ?, ?, ?, ?, '')",
        )
        .bind("legacy")
        .bind("old.txt")
        .bind(file_path.to_string_lossy().to_string())
        .bind(3i64)
        .bind("")
        .bind(now.to_rfc3339())
        .bind((now + ChronoDuration::hours(1)).to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();

        let response = test_app(state)
            .oneshot(admin_post("/admin/delete/legacy", "s3cret"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!file_path.exists());
    }

    #[tokio::test]
    async fn admin_delete_wrong_token_leaves_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        let (code, _) = upload_for_delete(&state).await;
        state.config.upload_token = Some("s3cret".to_string());

        let response = test_app(state.clone())
            .oneshot(admin_post(&format!("/admin/delete/{code}"), "wrong"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(state.config.data_dir.join("files").join(&code).exists());
    }

    #[tokio::test]
    async fn admin_delete_unknown_code_404() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());

        let response = test_app(state)
            .oneshot(admin_post("/admin/delete/nope", "s3cret"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_post_rate_limited_429() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.upload_token = Some("s3cret".to_string());
        state.lookup_limiter = RateLimiter::new(1);

        for expected in [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS] {
            let response = test_app(state.clone())
                .oneshot(
                    Request::post("/admin")
                        .header("content-type", "application/x-www-form-urlencoded")
                        .header("x-forwarded-for", "1.2.3.4")
                        .body(Body::from("token=s3cret"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::TOO_MANY_REQUESTS {
                assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "60");
            }
        }
    }

    #[test]
    fn ensure_writable_accepts_writable_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(ensure_writable(&dir).is_ok());
        assert!(
            !dir.join(".write-probe").exists(),
            "probe file must be cleaned up"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_writable_rejects_readonly_dir() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();

        // Root ignores directory permissions (the Docker test image runs
        // cargo test as root), so the failure path is untestable there.
        let marker = tmp.path().join("uid-marker");
        std::fs::write(&marker, b"").unwrap();
        if std::fs::metadata(&marker).unwrap().uid() == 0 {
            eprintln!("skipping ensure_writable_rejects_readonly_dir: running as root");
            return;
        }

        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&dir, perms).unwrap();

        let err = ensure_writable(&dir).unwrap_err().to_string();
        assert!(err.contains("is not writable"), "unexpected message: {err}");
        assert!(
            err.contains("chown -R 1000:1000"),
            "message must be actionable: {err}"
        );

        // Restore permissions so tempdir cleanup succeeds
        let mut restore = std::fs::metadata(&dir).unwrap().permissions();
        restore.set_mode(0o755);
        std::fs::set_permissions(&dir, restore).unwrap();
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let app = test_app(state);

        let response = app
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["status"], "ok");
    }

    #[test]
    fn resolve_base_url_env_override() {
        let mut config = test_config(PathBuf::from("./data"));
        config.base_url = Some("https://files.example.com".to_string());
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("internal:3000"));
        assert_eq!(
            resolve_base_url(&config, &headers),
            "https://files.example.com"
        );
    }

    #[test]
    fn resolve_base_url_falls_back_to_host_header() {
        let config = test_config(PathBuf::from("./data"));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("example.com"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(resolve_base_url(&config, &headers), "https://example.com");
    }

    #[test]
    fn reserved_codes_not_generated() {
        for code in ["raw", "static", "healthz", "delete", "admin", "share"] {
            assert!(is_reserved_code(code), "{code} must be reserved");
        }
        assert!(!is_reserved_code("abc12"));
    }

    #[test]
    fn access_log_line_format_basic() {
        let line = access_log_line(
            "upload",
            &[("ip", "1.2.3.4"), ("status", "201"), ("code", "ab3x9")],
        );
        let (timestamp, rest) = line.split_once(' ').unwrap();
        assert_eq!(
            timestamp.len(),
            20,
            "expected 2026-06-10T12:00:00Z form, got {timestamp}"
        );
        assert!(timestamp.ends_with('Z') && timestamp.contains('T'));
        assert_eq!(rest, "event=upload ip=1.2.3.4 status=201 code=ab3x9");
    }

    #[test]
    fn access_log_line_quotes_and_escapes_values() {
        let line = access_log_line("upload", &[("file", "report q2.pdf"), ("note", "a\"b")]);
        assert!(line.contains(r#"file="report q2.pdf""#));
        assert!(line.contains(r#"note="a\"b""#));
    }

    #[test]
    fn access_log_line_strips_control_chars() {
        let line = access_log_line("upload", &[("file", "evil\nevent=fake\x1b[31m")]);
        assert!(!line.contains('\n'), "newline must not survive: {line}");
        assert!(!line.contains('\x1b'));
        assert!(line.contains("evil?event=fake"));
    }

    #[test]
    fn parse_bool_values() {
        assert!(parse_bool(None, true));
        assert!(!parse_bool(None, false));
        for falsy in ["0", "false", "OFF", "no", " False "] {
            assert!(!parse_bool(Some(falsy), true), "{falsy} should disable");
        }
        for truthy in ["1", "true", "on", "yes", "anything"] {
            assert!(parse_bool(Some(truthy), false), "{truthy} should enable");
        }
        assert!(parse_bool(Some(""), true));
        assert!(!parse_bool(Some(""), false));
    }

    #[test]
    fn rate_limiter_disabled_when_zero() {
        assert!(RateLimiter::new(0).is_none());
        assert!(RateLimiter::new(1).is_some());
    }

    #[test]
    fn rate_limiter_refills_over_time() {
        let limiter = RateLimiter::new(60).unwrap(); // 1 token/sec refill
        let start = Instant::now();
        for _ in 0..60 {
            assert!(limiter.acquire_at("ip", start).is_ok());
        }
        assert!(
            limiter.acquire_at("ip", start).is_err(),
            "bucket should be empty"
        );
        assert!(
            limiter
                .acquire_at("ip", start + Duration::from_secs(2))
                .is_ok(),
            "bucket should refill over time"
        );
    }

    #[test]
    fn client_ip_ignores_forwarded_header_from_untrusted_peer() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 10.0.0.1"),
        );
        let addr: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        assert_eq!(client_ip(&headers, Some(&addr), &[]), "127.0.0.1");
        let elsewhere = parse_trusted_proxies("10.0.0.0/8").unwrap();
        assert_eq!(client_ip(&headers, Some(&addr), &elsewhere), "127.0.0.1");
        assert_eq!(client_ip(&HeaderMap::new(), Some(&addr), &[]), "127.0.0.1");
        assert_eq!(client_ip(&headers, None, &[]), "unknown");
    }

    #[test]
    fn client_ip_walks_forwarded_header_from_trusted_peer() {
        let trusted = parse_trusted_proxies("127.0.0.1, 10.0.0.0/8").unwrap();
        let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let ip = |forwarded: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in forwarded {
                headers.append("x-forwarded-for", HeaderValue::from_str(value).unwrap());
            }
            client_ip(&headers, Some(&peer), &trusted)
        };
        // The first untrusted hop from the right wins; the client's own
        // entries to its left are ignored
        assert_eq!(ip(&["6.6.6.6, 1.2.3.4"]), "1.2.3.4");
        assert_eq!(ip(&["6.6.6.6, 1.2.3.4, 10.1.2.3"]), "1.2.3.4");
        assert_eq!(ip(&["6.6.6.6", "1.2.3.4"]), "1.2.3.4");
        assert_eq!(ip(&["1.2.3.4:5678"]), "1.2.3.4");
        assert_eq!(ip(&["[2001:db8::1]:443"]), "2001:db8::1");
        // Every hop trusted: the farthest is the best we know
        assert_eq!(ip(&["10.0.0.7, 10.0.0.8"]), "10.0.0.7");
        // Unparsable hop or no header: stay on the last trusted address
        assert_eq!(ip(&["1.2.3.4, bogus"]), "127.0.0.1");
        assert_eq!(ip(&[]), "127.0.0.1");

        // A dual-stack listener reports IPv4 peers as IPv4-mapped IPv6
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:9999".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        assert_eq!(client_ip(&headers, Some(&mapped), &trusted), "1.2.3.4");
    }

    #[test]
    fn trusted_proxies_parse_and_match() {
        let nets = parse_trusted_proxies(" 172.16.0.0/12, 192.168.1.5 ,fd00::/8,").unwrap();
        assert_eq!(nets.len(), 3);
        let trusted = |ip: &str| nets.iter().any(|net| net.contains(ip.parse().unwrap()));
        assert!(trusted("172.17.0.1"));
        assert!(trusted("172.31.255.255"));
        assert!(!trusted("172.32.0.1"));
        assert!(trusted("192.168.1.5"));
        assert!(!trusted("192.168.1.6"));
        assert!(trusted("fd12::1"));
        assert!(!trusted("fe80::1"));
        assert!(
            parse_trusted_proxies("0.0.0.0/0").unwrap()[0].contains("8.8.8.8".parse().unwrap())
        );
        assert!(parse_trusted_proxies("::/0").unwrap()[0].contains("2001:db8::1".parse().unwrap()));
        assert!(parse_trusted_proxies("").unwrap().is_empty());
        for bad in ["nope", "localhost", "10.0.0.0/", "10.0.0.0/33", "::/129"] {
            assert!(parse_trusted_proxies(bad).is_err(), "{bad}");
        }
    }

    fn lookup_from(peer: &str, forwarded: &str) -> Request<Body> {
        let mut request = Request::get("/nope")
            .header("x-forwarded-for", forwarded)
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        request
    }

    #[tokio::test]
    async fn forwarded_header_only_honored_from_trusted_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.lookup_limiter = RateLimiter::new(1);

        // A direct client rotating X-Forwarded-For stays in its own bucket
        for (forwarded, expected) in [
            ("1.1.1.1", StatusCode::NOT_FOUND),
            ("2.2.2.2", StatusCode::TOO_MANY_REQUESTS),
        ] {
            let response = test_app(state.clone())
                .oneshot(lookup_from("203.0.113.7:4000", forwarded))
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "untrusted, xff {forwarded}");
        }

        // Behind a trusted proxy, each forwarded client gets its own bucket
        state.config.trusted_proxies = parse_trusted_proxies("172.16.0.0/12").unwrap();
        state.lookup_limiter = RateLimiter::new(1);
        for (forwarded, expected) in [
            ("1.1.1.1", StatusCode::NOT_FOUND),
            ("2.2.2.2", StatusCode::NOT_FOUND),
            ("9.9.9.9, 1.1.1.1", StatusCode::TOO_MANY_REQUESTS),
        ] {
            let response = test_app(state.clone())
                .oneshot(lookup_from("172.17.0.1:4000", forwarded))
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "trusted, xff {forwarded}");
        }
    }

    #[tokio::test]
    async fn upload_rate_limited_429() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.upload_limiter = RateLimiter::new(2);

        for expected in [
            StatusCode::CREATED,
            StatusCode::CREATED,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let body = "hello";
            let response = test_app(state.clone())
                .oneshot(
                    Request::put("/?name=f.txt")
                        .header("content-length", body.len().to_string())
                        .header("x-forwarded-for", "1.2.3.4")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::TOO_MANY_REQUESTS {
                // 2 a minute refills one every 30 seconds
                assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "30");
            }
        }
    }

    #[tokio::test]
    async fn rate_limit_keys_by_ip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.upload_limiter = RateLimiter::new(1);

        for (ip, expected) in [
            ("1.2.3.4", StatusCode::CREATED),
            ("1.2.3.4", StatusCode::TOO_MANY_REQUESTS),
            ("5.6.7.8", StatusCode::CREATED),
        ] {
            let body = "hello";
            let mut request = Request::put("/?name=f.txt")
                .header("content-length", body.len().to_string())
                .body(Body::from(body))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(ip.parse().unwrap(), 4000)));
            let response = test_app(state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "ip {ip}");
        }
    }

    #[tokio::test]
    async fn lookup_rate_limited_429() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.lookup_limiter = RateLimiter::new(1);

        let response = test_app(state.clone())
            .oneshot(
                Request::get("/nope1")
                    .header("x-forwarded-for", "1.2.3.4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = test_app(state.clone())
            .oneshot(
                Request::get("/nope2")
                    .header("x-forwarded-for", "1.2.3.4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        // Raw downloads share the lookup limiter
        let response = test_app(state)
            .oneshot(
                Request::get("/raw/nope3/f.txt")
                    .header("x-forwarded-for", "1.2.3.4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn upload_rejected_when_storage_cap_exceeded() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.max_total_storage = Some(15);

        let body = "elevenbytes"; // 11 bytes
        let response = test_app(state.clone())
            .oneshot(
                Request::put("/?name=a.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = test_app(state)
            .oneshot(
                Request::put("/?name=b.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["error"]["code"], "STORAGE_FULL");
    }

    #[tokio::test]
    async fn piped_upload_storage_cap_counts_bytes_written() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.max_total_storage = Some(15);

        let response = test_app(state.clone())
            .oneshot(piped_put("/?name=a.txt", &["eleven", "bytes"]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = test_app(state.clone())
            .oneshot(piped_put("/?name=b.txt", &["eleven", "bytes"]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data["error"]["code"], "STORAGE_FULL");
        assert_eq!(
            stored_file_count(&state),
            1,
            "the partial file must be removed"
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM uploads")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn upload_allowed_within_storage_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path()).await;
        state.config.max_total_storage = Some(1024);

        let body = "hello";
        let response = test_app(state)
            .oneshot(
                Request::put("/?name=a.txt")
                    .header("content-length", body.len().to_string())
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    // Orphans have no row, so the storage cap never sees them and only the
    // sweep reclaims their space. It must spare live files, uploads still being
    // written (no row yet, fresh mtime) and non-uploads such as .write-probe.
    #[tokio::test]
    async fn orphan_sweep_removes_only_stale_files_without_a_row() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let (live, _) = upload_for_delete(&state).await;
        let files = state.config.data_dir.join("files");
        let long_ago = std::time::SystemTime::now() - ORPHAN_MIN_AGE - Duration::from_secs(60);
        for name in [live.as_str(), "orphan", ".write-probe"] {
            let path = files.join(name);
            if !path.exists() {
                std::fs::write(&path, b"x").unwrap();
            }
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(long_ago).unwrap();
        }
        std::fs::write(files.join("inflight"), b"x").unwrap();

        assert_eq!(sweep_orphans(&state).await.unwrap(), 1);
        assert!(!files.join("orphan").exists());
        for kept in [live.as_str(), ".write-probe", "inflight"] {
            assert!(files.join(kept).exists(), "{kept} should survive the sweep");
        }
    }

    #[test]
    fn upload_page_shows_token_field_when_auth_enabled() {
        let mut config = test_config(PathBuf::from("./data"));
        config.upload_token = Some("s3cret".to_string());
        let html = render_upload_page(&config, "https://example.com");
        assert!(html.contains(r#"data-auth-required="true""#));
        assert!(
            html.contains("X-Upload-Token"),
            "quickstart should show the auth header"
        );
        assert!(
            !html.contains("s3cret"),
            "the token itself must never reach the page"
        );
    }

    #[test]
    fn upload_page_hides_token_field_when_open() {
        let config = test_config(PathBuf::from("./data"));
        let html = render_upload_page(&config, "https://example.com");
        assert!(html.contains(r#"data-auth-required="false""#));
        assert!(!html.contains("X-Upload-Token"));
    }

    #[test]
    fn upload_page_embeds_max_file_size() {
        let mut config = test_config(PathBuf::from("./data"));
        config.max_file_size = 1234;
        let html = render_upload_page(&config, "https://example.com");
        assert!(html.contains(r#"data-max-file-size="1234""#));
    }

    fn choice_values(config: &AppConfig) -> Vec<String> {
        expiry_choices(config)
            .into_iter()
            .map(|choice| choice.value)
            .collect()
    }

    #[test]
    fn expiry_options_respect_max_expiry() {
        let mut config = test_config(PathBuf::from("./data"));
        config.default_expiry = Duration::from_secs(3600);
        config.max_expiry = Duration::from_secs(3600);
        let choices = expiry_choices(&config);
        assert_eq!(choices[0].value, "");
        assert_eq!(choices[0].label, "1h (default)");
        let values = choice_values(&config);
        assert!(values.contains(&"30m".to_string()));
        assert!(
            !values.contains(&"1d".to_string()),
            "options above max_expiry must be dropped: {values:?}"
        );
        assert!(!values.contains(&"7d".to_string()));
        assert!(
            !values.contains(&"1h".to_string()),
            "default must not be duplicated"
        );
    }

    #[test]
    fn expiry_options_skip_default_duplicate() {
        // test_config: default 1h, bounds 5m..1d
        let config = test_config(PathBuf::from("./data"));
        let choices = expiry_choices(&config);
        assert_eq!(choices[0].value, "");
        assert_eq!(choices[0].label, "1h (default)");
        let values = choice_values(&config);
        assert!(values.contains(&"30m".to_string()));
        assert!(values.contains(&"1d".to_string()));
        assert!(!values.contains(&"1h".to_string()));
        assert!(!values.contains(&"7d".to_string()));
    }

    // The old String::replace renderer substituted placeholders sequentially
    // over the whole document, so a value could be re-substituted by a later
    // pass. Compiled templates interpolate once, per slot.
    #[tokio::test]
    async fn placeholder_shaped_filename_is_not_re_substituted() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path()).await;
        let record = UploadRecord {
            code: "abc".to_string(),
            original_filename: "{{download_url}}".to_string(),
            size_bytes: 3,
            sha256_hex: String::new(),
            crc32: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            delete_token: String::new(),
            collection: None,
        };
        let html = render_download_page(&record, "https://example.com", None, None, &state.config);
        assert!(
            html.contains("{{download_url}}"),
            "the filename must render literally, not as the URL it names"
        );
    }
}
