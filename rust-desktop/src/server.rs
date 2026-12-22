// SPDX-License-Identifier: GPL-3.0-only
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::Write,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Path as RoutePath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use hongguo_playback::resume_target;
use hongguo_playback::social::{
    Danmaku, DanmakuCursor, DiscoveryCursor, DiscoveryGroup, Reservation, Social,
    valid_discovery_filters,
};
use hongguo_playback::source::{
    AuthorizedSources, PlaybackScope, RemoteMp4, SelectedSource, authorized_media_client,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OnceCell, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::account::{Account, AccountStatus};
use crate::backup;
use crate::catalog::{Category, Detail, PreviewUnavailable, RankBoard, Series, Site, valid_id};
use crate::fmp4;
use crate::library::{LibraryStore, Preferences, WatchPosition};
use crate::media::{self, MediaSource};
use crate::prefetch::{PrefetchContext, PrefetchKey, PrefetchManager};
use crate::updates;

#[path = "cloud_library.rs"]
mod cloud_library;

const MAX_SESSIONS: usize = 6;

type DetailCache = HashMap<(Uuid, String), (Instant, CachedSeries)>;

type ApiResult<T> = Result<T, ApiError>;

struct ApiError(StatusCode, String);

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    fn gone() -> Self {
        Self(
            StatusCode::GONE,
            "播放会话已关闭，请重新打开该集".to_owned(),
        )
    }

    fn upstream(error: anyhow::Error) -> Self {
        let status = if error.is::<PreviewUnavailable>() {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_GATEWAY
        };
        Self(status, error.to_string())
    }

    fn storage(error: anyhow::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

struct Session {
    token: Uuid,
    series: Series,
    episode: String,
    number: usize,
    episode_count: usize,
    account_revision: Uuid,
    last_cloud_upload: Option<Instant>,
    danmaku_cursors: VecDeque<(Uuid, DanmakuCursor)>,
    media: MediaSource,
    fmp4: Arc<OnceCell<Arc<fmp4::Fmp4Index>>>,
    source: SelectedSource,
    compatible_source: Option<SelectedSource>,
    avc: bool,
    registered_source: bool,
    scope: PlaybackScope,
    cancel: CancellationToken,
    last_sequence: u64,
    last_used: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
struct App {
    registered: Arc<hongguo_playback::registered::RegisteredSource>,
    site: Site,
    social: Arc<Social>,
    discovery_cursors: Arc<Mutex<VecDeque<DiscoveryContinuation>>>,
    cloud: Arc<cloud_library::CloudLibrary>,
    reservation_writes: Arc<Mutex<(Uuid, HashMap<String, ReservationStatus>)>>,
    account: Arc<Account>,
    store: Arc<LibraryStore>,
    sources: Arc<AuthorizedSources>,
    full_media: reqwest::Client,
    sessions: Arc<Mutex<VecDeque<Session>>>,
    detail_cache: Arc<Mutex<DetailCache>>,
    prefetch: PrefetchManager,
    readers: Arc<Semaphore>,
    prepares: Arc<Semaphore>,
    update_download: Arc<Semaphore>,
    listen_mode: bool,
}

#[derive(Clone)]
struct CachedEpisodeMeta {
    id: String,
    number: usize,
    available: bool,
    full: bool,
}

#[derive(Clone)]
struct CachedSeries {
    series: Series,
    episodes: Vec<CachedEpisodeMeta>,
}

impl CachedSeries {
    fn from_detail(detail: &Detail) -> Self {
        Self {
            series: detail.series.clone(),
            episodes: detail
                .episodes
                .iter()
                .map(|row| CachedEpisodeMeta {
                    id: row.id.clone(),
                    number: row.number,
                    available: row.available,
                    full: row.full,
                })
                .collect(),
        }
    }
}

impl App {
    async fn account_site(&self) -> Site {
        self.site.with_cookie(self.account.authorization().await.1)
    }

    async fn detail(&self, site: &Site, id: &str) -> Result<Detail> {
        let detail = site.full_detail(id, &self.social).await?;
        let revision = self.account.authorization().await.0;
        let snapshot = CachedSeries::from_detail(&detail);
        let mut cache = self.detail_cache.lock().await;
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert((revision, id.to_owned()), (Instant::now(), snapshot));
        Ok(detail)
    }

    async fn detail_for_play(
        &self,
        site: &Site,
        revision: Uuid,
        series_id: &str,
        episode_id: &str,
    ) -> Result<CachedSeries> {
        {
            let cache = self.detail_cache.lock().await;
            if let Some((at, detail)) = cache.get(&(revision, series_id.to_owned()))
                && at.elapsed() < Duration::from_secs(300)
                && detail
                    .episodes
                    .iter()
                    .any(|row| row.id == episode_id && row.available)
            {
                return Ok(detail.clone());
            }
        }
        let detail = self.detail(site, series_id).await?;
        Ok(CachedSeries::from_detail(&detail))
    }
}

pub struct RunningServer {
    pub url: String,
    task: JoinHandle<()>,
    prefetch: PrefetchManager,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.task.abort();
        self.prefetch.shutdown();
    }
}

#[derive(Clone)]
enum GuardMode {
    Desktop { authority: String, origin: String },
    Listen,
}

fn index_html() -> Response {
    asset(
        "text/html; charset=utf-8",
        include_bytes!("../ui/index.html"),
    )
}

pub async fn start(data_dir: &Path) -> Result<RunningServer> {
    start_internal(data_dir, None).await
}

pub async fn start_with_listen(data_dir: &Path, listen: SocketAddr) -> Result<RunningServer> {
    start_internal(data_dir, Some(listen)).await
}

async fn start_internal(data_dir: &Path, listen: Option<SocketAddr>) -> Result<RunningServer> {
    let bind_addr = listen.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
    let listener = TcpListener::bind(bind_addr)
        .await
        .context("无法启动播放服务")?;
    let bound = listener.local_addr()?.to_string();
    let sources = std::env::var_os("HONGGUO_PLAYBACK_MANIFEST")
        .map(|path| AuthorizedSources::load(Path::new(&path)))
        .transpose()?
        .unwrap_or_default();
    let store = Arc::new(LibraryStore::open(data_dir)?);
    let registered = hongguo_playback::registered::RegisteredSource::new()?;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let registered =
        registered.with_profile_store(crate::vault::AnonymousProfileVault::new(data_dir));
    let registered = Arc::new(registered);
    let app = App {
        social: Arc::new(Social::new(registered.clone())?),
        discovery_cursors: Arc::default(),
        cloud: Arc::default(),
        registered,
        reservation_writes: Arc::new(Mutex::new((Uuid::nil(), HashMap::new()))),
        site: Site::new().context("无法初始化官网连接")?,
        store,
        account: Arc::new(Account::new(data_dir)?),
        sources: Arc::new(sources),
        full_media: authorized_media_client()?,
        sessions: Arc::new(Mutex::new(VecDeque::new())),
        detail_cache: Arc::new(Mutex::new(HashMap::new())),
        prefetch: PrefetchManager::new(data_dir),
        readers: Arc::new(Semaphore::new(24)),
        prepares: Arc::new(Semaphore::new(8)),
        update_download: Arc::new(Semaphore::new(1)),
        listen_mode: listen.is_some(),
    };
    let prefetch = app.prefetch.clone();
    let account = app.account.clone();
    tokio::spawn(async move { account.restore().await });
    let routes = Router::new()
        .route("/", get(|| async { index_html() }))
        .route("/index.html", get(|| async { index_html() }))
        .route(
            "/danmaku.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/danmaku.js"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/app.js"),
                )
            }),
        )
        .route(
            "/settings.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/settings.js"),
                )
            }),
        )
        .route(
            "/mse.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/mse.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async { asset("text/css; charset=utf-8", include_bytes!("../ui/style.css")) }),
        )
        .route(
            "/logo.png",
            get(|| async {
                asset(
                    "image/png",
                    include_bytes!("../../assets/brand/logo-pixel.png"),
                )
            }),
        )
        .route(
            "/brand.png",
            get(|| async {
                asset(
                    "image/png",
                    include_bytes!(
                        "../../kotlin-tv/app/src/main/res/drawable-nodpi/brand_mark.png"
                    ),
                )
            }),
        )
        .route("/api/catalog", get(catalog))
        .route(
            "/discovery.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/discovery.js"),
                )
            }),
        )
        .route("/api/discovery", post(discovery))
        .route("/api/search/suggestions", get(search_suggestions))
        .route(
            "/api/search/recent",
            get(recent_searches)
                .post(remember_search)
                .delete(clear_recent_searches),
        )
        .route("/api/rank", get(rank))
        .route("/api/preferences", get(preferences).post(save_preferences))
        .route(
            "/api/app",
            get(|| async {
                Json(serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "project": updates::PROJECT,
                }))
            }),
        )
        .route("/api/update", get(check_update))
        .route(
            "/api/update/download",
            get(download_update).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route("/api/account", get(account_status).delete(account_logout))
        .route(
            "/api/account/qr",
            post(account_start).delete(account_cancel),
        )
        .route("/api/account/qr/{id}", get(account_qr).post(account_poll))
        .route("/api/detail/{id}", get(detail))
        .route("/api/detail/{id}/related", get(related_works))
        .route("/api/reservations", get(reservations).post(reserve))
        .route(
            "/api/detail/{id}/episodes/{episode}/comments",
            get(episode_comments),
        )
        .route("/api/library", get(library))
        .route("/api/cloud-history", get(cloud_library::cloud_history))
        .route(
            "/api/cloud-favorite",
            get(cloud_library::cloud_favorites).post(cloud_library::cloud_favorite),
        )
        .route(
            "/api/library/backup",
            get(export_backup).post(import_backup),
        )
        .route("/api/favorite", post(favorite))
        .route("/api/later", post(later))
        .route("/api/prefetch/{series}", get(prefetch_status))
        .route("/api/play", post(play))
        .route("/api/play/{token}", delete(stop))
        .route("/api/play/{token}/progress", post(progress))
        .route("/api/play/{token}/recover", post(recover))
        .route("/api/play/{token}/next-season", get(next_season))
        .route("/api/play/{token}/danmaku", get(danmaku))
        .route("/media/{token}", get(video))
        .route("/media/{token}/fmp4/manifest", get(fmp4_manifest))
        .route("/media/{token}/fmp4/init", get(fmp4_init))
        .route("/media/{token}/fmp4/segment/{index}", get(fmp4_segment))
        .with_state(app)
        .layer(middleware::from_fn(compress_response));
    let (url, router) = if listen.is_some() {
        let mode = GuardMode::Listen;
        let router = routes.layer(middleware::from_fn(move |request: Request, next: Next| {
            let mode = mode.clone();
            async move { guard(request, next, &mode).await }
        }));
        (format!("http://{bound}/"), router)
    } else {
        let origin = format!("http://{bound}");
        let route = format!("/{}", Uuid::new_v4().simple());
        let url = format!("{origin}{route}/index.html");
        let mode = GuardMode::Desktop {
            authority: bound,
            origin,
        };
        let router = Router::new()
            .nest(&route, routes)
            .layer(middleware::from_fn(move |request: Request, next: Next| {
                let mode = mode.clone();
                async move { guard(request, next, &mode).await }
            }));
        (url, router)
    };
    let task = tokio::spawn(async move {
        if axum::serve(listener, router).await.is_err() {
            eprintln!("桌面播放服务已停止");
        }
    });
    Ok(RunningServer {
        url,
        task,
        prefetch,
    })
}

fn origin_matches_host(origin: &str, host: &str) -> bool {
    let host = host.trim();
    if host.is_empty()
        || host
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || matches!(ch, '/' | '?' | '#' | '@'))
    {
        return false;
    }
    let Ok(origin_url) = reqwest::Url::parse(origin) else {
        return false;
    };
    if !matches!(origin_url.scheme(), "http" | "https")
        || !origin_url.username().is_empty()
        || origin_url.password().is_some()
        || origin_url.path() != "/"
        || origin_url.query().is_some()
        || origin_url.fragment().is_some()
    {
        return false;
    }
    let Ok(host_url) = reqwest::Url::parse(&format!("{}://{host}", origin_url.scheme())) else {
        return false;
    };
    if !host_url.username().is_empty()
        || host_url.password().is_some()
        || host_url.path() != "/"
        || host_url.query().is_some()
        || host_url.fragment().is_some()
    {
        return false;
    }
    origin_url.host_str().is_some()
        && origin_url.host_str() == host_url.host_str()
        && origin_url.port_or_known_default() == host_url.port_or_known_default()
}

async fn guard(request: Request, next: Next, mode: &GuardMode) -> Response {
    let headers = request.headers();
    let allowed = match mode {
        GuardMode::Desktop { authority, origin } => {
            headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                == Some(authority.as_str())
                && headers
                    .get(header::ORIGIN)
                    .is_none_or(|value| value.as_bytes() == origin.as_bytes())
        }
        GuardMode::Listen => {
            let host = headers
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            match host {
                Some(host) => headers.get(header::ORIGIN).is_none_or(|value| {
                    value
                        .to_str()
                        .ok()
                        .is_some_and(|origin| origin_matches_host(origin, host))
                }),
                None => false,
            }
        }
    };
    if !allowed {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    let csp = match mode {
        GuardMode::Desktop { .. } => {
            "default-src 'self'; img-src 'self' https:; media-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
        }
        GuardMode::Listen => {
            "default-src 'self'; img-src 'self' https:; media-src 'self' blob: https:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
        }
    };
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(csp));
    response
}

const GZIP_MIN_BYTES: usize = 256;
const GZIP_MAX_BYTES: usize = 8 * 1024 * 1024;

fn accepts_gzip(headers: &HeaderMap) -> bool {
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or("").trim();
            if !coding.eq_ignore_ascii_case("gzip") && !coding.eq_ignore_ascii_case("x-gzip") {
                continue;
            }
            let mut quality = 1.0_f32;
            for param in parts {
                if let Some((key, val)) = param.split_once('=')
                    && key.trim().eq_ignore_ascii_case("q")
                    && let Ok(parsed) = val.trim().parse::<f32>()
                {
                    quality = parsed;
                }
            }
            if quality > 0.0 {
                return true;
            }
        }
    }
    false
}

fn is_compressible_content_type(headers: &HeaderMap) -> bool {
    let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or("").trim();
    mime.starts_with("text/")
        || mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("image/svg+xml")
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    let already_varies = headers.get_all(header::VARY).iter().any(|value| {
        value.to_str().is_ok_and(|raw| {
            raw.split(',').any(|token| {
                let token = token.trim();
                token == "*" || token.eq_ignore_ascii_case("accept-encoding")
            })
        })
    });
    if !already_varies {
        headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
}

async fn compress_response(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let client_accepts_gzip = accepts_gzip(request.headers());
    let mut response = next.run(request).await;

    if method == Method::HEAD
        || path.starts_with("/media/")
        || path == "/api/update/download"
        || response.headers().contains_key(header::CONTENT_ENCODING)
    {
        return response;
    }
    let status = response.status();
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status == StatusCode::PARTIAL_CONTENT
    {
        return response;
    }
    if !is_compressible_content_type(response.headers()) {
        return response;
    }

    append_vary_accept_encoding(response.headers_mut());
    if !client_accepts_gzip {
        return response;
    }
    if let Some(exact) = response.body().size_hint().exact() {
        let exact = usize::try_from(exact).unwrap_or(usize::MAX);
        if !(GZIP_MIN_BYTES..=GZIP_MAX_BYTES).contains(&exact) {
            return response;
        }
    }

    let (mut parts, body) = response.into_parts();
    let Ok(raw) = axum::body::to_bytes(body, GZIP_MAX_BYTES).await else {
        return Response::from_parts(parts, Body::empty());
    };
    if raw.len() < GZIP_MIN_BYTES {
        return Response::from_parts(parts, Body::from(raw));
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    if encoder.write_all(&raw).is_ok()
        && let Ok(compressed) = encoder.finish()
        && compressed.len() < raw.len()
    {
        parts
            .headers
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        if let Ok(len) = HeaderValue::from_str(&compressed.len().to_string()) {
            parts.headers.insert(header::CONTENT_LENGTH, len);
        } else {
            parts.headers.remove(header::CONTENT_LENGTH);
        }
        return Response::from_parts(parts, Body::from(compressed));
    }
    Response::from_parts(parts, Body::from(raw))
}

fn asset(content_type: &'static str, bytes: &'static [u8]) -> Response {
    ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response()
}

#[derive(Deserialize)]
struct DiscoveryQuery {
    filters: BTreeMap<String, String>,
    cursor: Option<Uuid>,
}

struct DiscoveryContinuation {
    id: Uuid,
    issued: Instant,
    cursor: DiscoveryCursor,
}

#[derive(Serialize)]
struct DiscoveryResponse {
    items: Vec<Series>,
    groups: Vec<DiscoveryGroup>,
    next: Option<Uuid>,
}

async fn discovery(
    State(app): State<App>,
    Json(query): Json<DiscoveryQuery>,
) -> ApiResult<Json<DiscoveryResponse>> {
    if !valid_discovery_filters(&query.filters) {
        return Err(ApiError::bad_request("筛选条件无效"));
    }
    let continuation = if let Some(id) = query.cursor {
        let mut rows = app.discovery_cursors.lock().await;
        rows.retain(|row| row.issued.elapsed() < Duration::from_secs(1800));
        let row = rows
            .iter()
            .find(|row| row.id == id && row.cursor.matches_filters(&query.filters))
            .ok_or_else(|| ApiError::bad_request("筛选续页已失效，请刷新结果"))?;
        Some(row.cursor.clone())
    } else {
        None
    };
    let page = app
        .social
        .discover(&query.filters, continuation.as_ref())
        .await
        .map_err(ApiError::upstream)?;
    let next = if let Some(cursor) = page.next {
        let mut rows = app.discovery_cursors.lock().await;
        let id = Uuid::new_v4();
        if rows.len() >= 256 {
            rows.pop_front();
        }
        rows.push_back(DiscoveryContinuation {
            id,
            issued: Instant::now(),
            cursor,
        });
        Some(id)
    } else {
        None
    };
    Ok(Json(DiscoveryResponse {
        items: page.items,
        groups: page.groups,
        next,
    }))
}

#[derive(Deserialize)]
struct CatalogQuery {
    category: Option<Category>,
    topic: Option<String>,
    q: Option<String>,
    page: Option<u32>,
}

async fn catalog(
    State(app): State<App>,
    Query(query): Query<CatalogQuery>,
) -> ApiResult<impl IntoResponse> {
    let page = query.page.unwrap_or(1);
    if !(1..=100).contains(&page) {
        return Err(ApiError::bad_request("页码无效"));
    }
    let keyword = query.q.as_deref().unwrap_or_default().trim();
    if keyword.chars().count() > 80 {
        return Err(ApiError::bad_request("搜索词最多 80 个字"));
    }
    let site = app.account_site().await;
    let result = if keyword.is_empty() {
        let category = query.category.unwrap_or(Category::Real);
        match query.topic.as_deref() {
            Some(topic) => site.discover_topic(category, topic, page).await,
            None => site.discover(category, page).await,
        }
    } else {
        match app.social.search(keyword, page).await {
            Ok(results) => Ok(results),
            Err(primary_err) => match site.search(keyword, page).await {
                Ok(results) => Ok(results),
                Err(_) => Err(primary_err),
            },
        }
    };
    result.map(Json).map_err(ApiError::upstream)
}

#[derive(Deserialize)]
struct SearchKeyword {
    q: String,
}

async fn search_suggestions(
    State(app): State<App>,
    Query(query): Query<SearchKeyword>,
) -> ApiResult<Json<Vec<String>>> {
    let keyword = query.q.trim();
    if keyword.chars().count() > 80 {
        return Err(ApiError::bad_request("搜索词最多 80 个字"));
    }
    app.site
        .suggestions(keyword)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

async fn recent_searches(State(app): State<App>) -> ApiResult<Json<Vec<String>>> {
    app.store
        .recent_searches()
        .map(Json)
        .map_err(ApiError::storage)
}

async fn remember_search(
    State(app): State<App>,
    Json(query): Json<SearchKeyword>,
) -> ApiResult<StatusCode> {
    let keyword = query.q.trim();
    if keyword.is_empty() || keyword.chars().count() > 80 {
        return Err(ApiError::bad_request("请输入 1 到 80 个字的搜索词"));
    }
    app.store
        .remember_search(keyword.to_owned())
        .map_err(ApiError::storage)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_recent_searches(State(app): State<App>) -> ApiResult<StatusCode> {
    app.store
        .clear_recent_searches()
        .map_err(ApiError::storage)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn episode_comments(
    State(app): State<App>,
    RoutePath((series, episode)): RoutePath<(String, String)>,
) -> ApiResult<impl IntoResponse> {
    if !valid_id(&series) || !valid_id(&episode) {
        return Err(ApiError::bad_request("分集编号无效"));
    }
    app.site
        .episode_comments(&series, &episode)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

#[derive(Deserialize)]
struct RankQuery {
    board: RankBoard,
    page: Option<u32>,
}

async fn rank(
    State(app): State<App>,
    Query(query): Query<RankQuery>,
) -> ApiResult<impl IntoResponse> {
    let page = query.page.unwrap_or(1);
    if !(1..=100).contains(&page) {
        return Err(ApiError::bad_request("页码无效"));
    }
    app.site
        .rank(query.board, page)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

async fn preferences(State(app): State<App>) -> ApiResult<Json<Preferences>> {
    app.store.preferences().map(Json).map_err(ApiError::storage)
}

async fn check_update(State(app): State<App>) -> ApiResult<Json<Option<updates::Update>>> {
    updates::check(&app.site.media_client)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

#[derive(Deserialize)]
struct UpdateDownloadQuery {
    version: String,
}

async fn download_update(
    State(app): State<App>,
    Query(query): Query<UpdateDownloadQuery>,
) -> ApiResult<Response> {
    if semver::Version::parse(&query.version).is_err() {
        return Err(ApiError::bad_request("更新版本无效"));
    }
    let permit = app
        .update_download
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS, "已有更新下载正在进行".into()))?;
    let route = app
        .store
        .preferences()
        .map_err(ApiError::storage)?
        .update_route;
    let (mut file, installer) = updates::download(&app.site.media_client, &query.version, route)
        .await
        .map_err(ApiError::upstream)?;
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match file.read(&mut buffer).await {
                Ok(0) => break,
                Ok(size) => yield Ok::<_, std::io::Error>(Bytes::copy_from_slice(&buffer[..size])),
                Err(error) => { yield Err(error); break; }
            }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, installer.size.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", installer.name),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

async fn save_preferences(
    State(app): State<App>,
    Json(preferences): Json<Preferences>,
) -> ApiResult<Json<Preferences>> {
    preferences
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    tokio::task::spawn_blocking(move || app.store.set_preferences(preferences))
        .await
        .context("无法保存设置")
        .map_err(ApiError::storage)?
        .map_err(ApiError::storage)?;
    Ok(Json(preferences))
}

async fn account_status(State(app): State<App>) -> Json<AccountStatus> {
    Json(app.account.status().await)
}

#[derive(Deserialize)]
struct AccountStart {
    remember: bool,
}

async fn account_start(
    State(app): State<App>,
    Json(request): Json<AccountStart>,
) -> ApiResult<Json<AccountStatus>> {
    app.account
        .start_qr(request.remember)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

async fn account_cancel(State(app): State<App>) -> Json<AccountStatus> {
    Json(app.account.cancel().await)
}

async fn account_qr(State(app): State<App>, RoutePath(id): RoutePath<Uuid>) -> ApiResult<Response> {
    let (format, image) = app
        .account
        .image(id)
        .await
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "二维码已失效".to_owned()))?;
    Ok((
        [(header::CONTENT_TYPE, format)],
        Body::from(axum::body::Bytes::from_owner(image)),
    )
        .into_response())
}

async fn account_poll(
    State(app): State<App>,
    RoutePath(id): RoutePath<Uuid>,
) -> ApiResult<Json<AccountStatus>> {
    app.account
        .poll(id)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

async fn account_logout(State(app): State<App>) -> ApiResult<Json<AccountStatus>> {
    let mut sessions = app.sessions.lock().await;
    let status = app.account.logout().await.map_err(ApiError::storage)?;
    sessions.clear();
    app.detail_cache.lock().await.clear();
    app.prefetch.clear();
    Ok(Json(status))
}

#[derive(Serialize)]
struct PlaybackResume {
    episode: String,
    position: i64,
}

#[derive(Serialize)]
struct DetailResponse {
    #[serde(flatten)]
    detail: Detail,
    resume: Option<PlaybackResume>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ResumeSource {
    #[default]
    All,
    Local,
    Account,
}

#[derive(Deserialize)]
struct DetailQuery {
    #[serde(default)]
    resume: ResumeSource,
}

async fn detail(
    State(app): State<App>,
    RoutePath(id): RoutePath<String>,
    Query(query): Query<DetailQuery>,
) -> ApiResult<impl IntoResponse> {
    if !valid_id(&id) {
        return Err(ApiError::bad_request("剧集编号无效"));
    }
    let site = app.account_site().await;
    let detail = app.detail(&site, &id).await.map_err(ApiError::upstream)?;
    let history = if query.resume == ResumeSource::Account {
        None
    } else {
        app.store.history_for(&id).map_err(ApiError::storage)?
    };
    let has_full = detail.episodes.iter().any(|episode| episode.full);
    let available: Vec<_> = detail
        .episodes
        .iter()
        .filter(|episode| episode.available && (!has_full || episode.full))
        .collect();
    let matched = history.as_ref().and_then(|entry| {
        let saved = detail
            .episodes
            .iter()
            .find(|episode| episode.id == entry.episode);
        let episode = match saved {
            Some(episode) => episode,
            None if entry.full_source => detail.episodes.get(entry.number.checked_sub(1)?)?,
            None => return None,
        };
        available
            .iter()
            .position(|candidate| candidate.id == episode.id && candidate.full == entry.full_source)
    });
    let position = history
        .as_ref()
        .map_or(0, |entry| i64::try_from(entry.position).unwrap_or(i64::MAX));
    let completed = history.as_ref().is_some_and(|entry| entry.completed);
    let cloud = if query.resume == ResumeSource::Local {
        None
    } else {
        cloud_library::cached_resume(&app, &id).await
    };
    let (matched, position, completed) = cloud
        .filter(|row| row.updated_at > 0 && position_is_newer(&history, row.updated_at))
        .and_then(|row| {
            let index = available
                .iter()
                .position(|episode| episode.full && episode.id == row.episode)
                .or_else(|| {
                    available
                        .iter()
                        .position(|episode| episode.full && episode.number == row.number)
                })?;
            Some((
                Some(index),
                i64::try_from(row.position).unwrap_or(i64::MAX),
                row.completed,
            ))
        })
        .unwrap_or((matched, position, completed));
    let resume =
        resume_target(available.len(), matched, position, completed).map(|target| PlaybackResume {
            episode: available[target.index].id.clone(),
            position: target.position,
        });
    Ok(Json(DetailResponse { detail, resume }))
}

fn position_is_newer(local: &Option<crate::library::History>, updated_at: u64) -> bool {
    local
        .as_ref()
        .is_none_or(|entry| !entry.full_source || updated_at > entry.updated_at)
}

#[derive(Deserialize)]
struct RelatedQuery {
    #[serde(default)]
    title: String,
}

async fn related_works(
    State(app): State<App>,
    RoutePath(id): RoutePath<String>,
    Query(query): Query<RelatedQuery>,
) -> ApiResult<impl IntoResponse> {
    if !valid_id(&id) {
        return Err(ApiError::bad_request("剧集编号无效"));
    }
    if query.title.chars().count() > 300 {
        return Err(ApiError::bad_request("剧集标题过长"));
    }
    app.social
        .related_in_season_order(&id, &query.title)
        .await
        .map(Json)
        .map_err(ApiError::upstream)
}

#[derive(Deserialize)]
struct ReservationQuery {
    online: bool,
}

#[derive(Deserialize)]
struct ReserveSelection {
    from: String,
    id: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReservationStatus {
    Confirmed,
    Submitted,
    Unknown,
}

fn sign_in_required() -> ApiError {
    ApiError(StatusCode::UNAUTHORIZED, "请先登录红果账户".to_owned())
}

async fn reservations(
    State(app): State<App>,
    Query(query): Query<ReservationQuery>,
) -> ApiResult<Json<Vec<Reservation>>> {
    let (revision, cookie) = app.account.authorization().await;
    let cookie = cookie.ok_or_else(sign_in_required)?;
    let result = app.social.reservations(&cookie, query.online).await;
    if revision != app.account.authorization().await.0 {
        return Err(sign_in_required());
    }
    result.map(Json).map_err(ApiError::upstream)
}

async fn reserve(
    State(app): State<App>,
    Json(selection): Json<ReserveSelection>,
) -> ApiResult<Json<ReservationStatus>> {
    if !valid_id(&selection.from) || !selection.id.parse::<i64>().is_ok_and(|id| id > 0) {
        return Err(ApiError::bad_request("预约编号无效"));
    }
    let mut writes = app.reservation_writes.lock().await;
    let (revision, cookie) = app.account.authorization().await;
    let cookie = cookie.ok_or_else(sign_in_required)?;
    if writes.0 != revision {
        *writes = (revision, HashMap::new());
    }
    let states = &mut writes.1;
    let mut state = states.get(&selection.id).copied();
    if matches!(state, Some(ReservationStatus::Confirmed)) {
        return Ok(Json(ReservationStatus::Confirmed));
    }
    if state.is_none() {
        let related = app
            .social
            .related(&selection.from)
            .await
            .map_err(ApiError::upstream)?;
        let work = related
            .iter()
            .find(|work| work.upcoming && work.series.id == selection.id)
            .ok_or_else(|| ApiError::bad_request("这部作品当前不可预约"))?;
        let rows = app.social.reservations(&cookie, false).await;
        if revision != app.account.authorization().await.0 {
            return Err(sign_in_required());
        }
        if rows
            .map_err(ApiError::upstream)?
            .iter()
            .any(|row| row.matches(&selection.id))
        {
            states.insert(selection.id, ReservationStatus::Confirmed);
            return Ok(Json(ReservationStatus::Confirmed));
        }
        let request = app
            .social
            .prepare_reservation(&cookie, work)
            .await
            .map_err(ApiError::upstream)?;
        if revision != app.account.authorization().await.0 {
            return Err(sign_in_required());
        }
        // Preserve the write outcome across disconnected browser requests. Only an explicit
        // provider rejection makes another submission safe for the same account revision.
        states.insert(selection.id.clone(), ReservationStatus::Unknown);
        state = Some(match request.submit().await {
            Ok(()) => {
                states.insert(selection.id.clone(), ReservationStatus::Submitted);
                ReservationStatus::Submitted
            }
            Err(error) if error.is_explicit_rejection() => {
                states.remove(&selection.id);
                return Err(ApiError::upstream(error.into()));
            }
            Err(_) => ReservationStatus::Unknown,
        });
    }

    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
        if revision != app.account.authorization().await.0 {
            return Err(sign_in_required());
        }
        let rows = app.social.reservations(&cookie, false).await;
        if revision != app.account.authorization().await.0 {
            return Err(sign_in_required());
        }
        if rows.is_ok_and(|rows| rows.iter().any(|row| row.matches(&selection.id))) {
            states.insert(selection.id, ReservationStatus::Confirmed);
            return Ok(Json(ReservationStatus::Confirmed));
        }
    }
    Ok(Json(state.unwrap_or(ReservationStatus::Unknown)))
}

#[derive(Deserialize)]
struct DanmakuQuery {
    start: u64,
    duration: u64,
    cursor: Option<Uuid>,
}

#[derive(Serialize)]
struct DanmakuResponse {
    next_ms: u64,
    next_cursor: Option<Uuid>,
    items: Vec<Danmaku>,
}

async fn danmaku(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
    Query(query): Query<DanmakuQuery>,
) -> ApiResult<Json<DanmakuResponse>> {
    if query.start >= query.duration || query.duration > 86_400_000 {
        return Err(ApiError::bad_request("弹幕请求范围无效"));
    }
    let (series, episode, cancel, cursor) = {
        let sessions = app.sessions.lock().await;
        let session = sessions
            .iter()
            .find(|row| row.token == token && row.last_used.elapsed().as_secs() < 3600)
            .ok_or_else(ApiError::gone)?;
        let cursor = if let Some(id) = query.cursor {
            let (_, cursor) = session
                .danmaku_cursors
                .iter()
                .find(|(key, cursor)| {
                    *key == id
                        && cursor.matches_position(
                            &session.series.id,
                            &session.episode,
                            query.start,
                            query.duration,
                        )
                })
                .ok_or_else(|| ApiError::bad_request("弹幕续页已失效"))?;
            Some(cursor.clone())
        } else {
            None
        };
        (
            session.series.id.clone(),
            session.episode.clone(),
            session.cancel.clone(),
            cursor,
        )
    };
    let page = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ApiError::gone()),
        page = app.social.danmaku(&series, &episode, query.start, query.duration, cursor.as_ref()) => {
            page.map_err(ApiError::upstream)?
        }
    };
    let next_cursor = if let Some(cursor) = page.next_cursor {
        let mut sessions = app.sessions.lock().await;
        let session = sessions
            .iter_mut()
            .find(|row| row.token == token)
            .ok_or_else(ApiError::gone)?;
        let id = Uuid::new_v4();
        if session.danmaku_cursors.len() >= 8 {
            session.danmaku_cursors.pop_front();
        }
        session.danmaku_cursors.push_back((id, cursor));
        Some(id)
    } else {
        None
    };
    Ok(Json(DanmakuResponse {
        next_ms: page.next_ms,
        next_cursor,
        items: page.items,
    }))
}

async fn library(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    app.store.read().map(Json).map_err(ApiError::storage)
}

async fn export_backup(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    let library = app.store.read().map_err(ApiError::storage)?;
    let bytes = backup::encode(&library).map_err(ApiError::storage)?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"hongguotv-library.json\"",
            ),
        ],
        bytes,
    ))
}

#[derive(Deserialize)]
struct ImportOptions {
    #[serde(default)]
    restore_settings: bool,
}

async fn import_backup(
    State(app): State<App>,
    Query(options): Query<ImportOptions>,
    bytes: Bytes,
) -> ApiResult<Json<backup::ImportCounts>> {
    let imported =
        backup::decode(&bytes).map_err(|error| ApiError::bad_request(error.to_string()))?;
    let mut counts = imported.counts();
    let playback = options
        .restore_settings
        .then(|| imported.playback_preferences())
        .transpose()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    counts.preferences = tokio::task::spawn_blocking(move || {
        app.store.update(|library| {
            imported.merge(library);
            if let Some(settings) = playback {
                library.preferences.quality = settings.quality;
                library.preferences.speed = settings.speed;
                library.preferences.frame = settings.frame;
                library.preferences.rotation = settings.rotation;
                library.preferences.auto_next = settings.auto_next;
                library.preferences.show_progress = settings.show_progress;
            }
        })?;
        playback.map(|_| app.store.preferences()).transpose()
    })
    .await
    .context("无法导入备份")
    .map_err(ApiError::storage)?
    .map_err(ApiError::storage)?;
    Ok(Json(counts))
}

#[derive(Deserialize)]
struct SavedSeriesChange {
    id: String,
    saved: bool,
}

async fn favorite(
    State(app): State<App>,
    Json(change): Json<SavedSeriesChange>,
) -> ApiResult<StatusCode> {
    save_series(app, change, LibraryStore::set_favorite).await
}

async fn later(
    State(app): State<App>,
    Json(change): Json<SavedSeriesChange>,
) -> ApiResult<StatusCode> {
    save_series(app, change, LibraryStore::set_later).await
}

async fn save_series(
    app: App,
    change: SavedSeriesChange,
    update: fn(&LibraryStore, &str, Option<Series>) -> Result<()>,
) -> ApiResult<StatusCode> {
    if !valid_id(&change.id) {
        return Err(ApiError::bad_request("剧集编号无效"));
    }
    let series = if change.saved {
        Some(match app.social.series(&change.id).await {
            Ok(series) => series,
            Err(primary_err) => match app.account_site().await.series(&change.id).await {
                Ok(series) => series,
                Err(_) => return Err(ApiError::upstream(primary_err)),
            },
        })
    } else {
        None
    };
    tokio::task::spawn_blocking(move || update(&app.store, &change.id, series))
        .await
        .context("无法保存剧集")
        .map_err(ApiError::storage)?
        .map_err(ApiError::storage)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Selection {
    series: String,
    episode: String,
    quality: Option<u16>,
    scope: Option<PlaybackScope>,
    #[serde(default)]
    prefer_avc: bool,
}

#[derive(Serialize)]
struct Playback {
    recoverable: bool,
    compatible: bool,
    cached: bool,
    token: Uuid,
    quality: u16,
    qualities: Vec<u16>,
    scope: PlaybackScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct_url: Option<String>,
}

fn direct_url_for(
    listen_mode: bool,
    media: &MediaSource,
    source: &SelectedSource,
) -> Option<String> {
    if !listen_mode || source.key.is_some() || source.referer.is_some() {
        return None;
    }
    let MediaSource::Remote(remote) = media else {
        return None;
    };
    let url = remote.url();
    (url.scheme() == "https").then(|| url.to_string())
}

async fn prefetch_status(
    State(app): State<App>,
    RoutePath(series): RoutePath<String>,
) -> ApiResult<impl IntoResponse> {
    if !valid_id(&series) {
        return Err(ApiError::bad_request("剧集编号无效"));
    }
    let revision = app.account.authorization().await.0;
    let episodes = app.prefetch.cached_episodes(revision, &series);
    Ok(Json(serde_json::json!({ "episodes": episodes })))
}

async fn play(
    State(app): State<App>,
    Json(selection): Json<Selection>,
) -> ApiResult<impl IntoResponse> {
    if !valid_id(&selection.series) || !valid_id(&selection.episode) {
        return Err(ApiError::bad_request("剧集编号无效"));
    }
    let _permit = app.prepares.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "正在打开其他分集，请稍后重试".to_owned(),
        )
    })?;
    let (authorization, cookie) = app.account.authorization().await;
    let site = app.site.with_cookie(cookie);
    let detail = app
        .detail_for_play(&site, authorization, &selection.series, &selection.episode)
        .await
        .map_err(ApiError::upstream)?;
    let episode_count = detail.episodes.len();
    let current_index = detail
        .episodes
        .iter()
        .position(|row| row.id == selection.episode && row.available)
        .ok_or_else(|| ApiError::upstream(PreviewUnavailable.into()))?;
    let episode = detail.episodes[current_index].clone();
    let scope = selection.scope.unwrap_or(if episode.full {
        PlaybackScope::Full
    } else {
        PlaybackScope::Preview
    });
    let maximum = app.store.preferences().map_err(ApiError::storage)?.quality;
    let prefer_avc = selection.prefer_avc || app.listen_mode;
    let key = PrefetchKey::new(
        authorization,
        &selection.series,
        &episode.id,
        scope,
        prefer_avc,
    );

    let (media, source, compatible_source, source_is_avc, registered_source) = if let Some(cached) =
        app.prefetch.lookup(&key, maximum, selection.quality)
    {
        (
            MediaSource::Cached(cached.file),
            cached.source,
            cached.compatible_source,
            cached.avc,
            cached.registered_source,
        )
    } else {
        // Avoid competing with a background download for the exact episode being opened.
        app.prefetch.cancel_if_downloading(&key);
        let (sources, registered_source) = match scope {
            PlaybackScope::Full => match app.sources.for_episode(&selection.series, &episode.id) {
                Some(ladder) => (ladder.clone(), false),
                None => {
                    let preferred_qualities = match selection.quality {
                        Some(quality) if quality != maximum => vec![quality, maximum],
                        _ => vec![maximum],
                    };
                    let ladder = app
                        .registered
                        .ladder_for(&episode.id, &preferred_qualities, prefer_avc)
                        .await
                        .map_err(|error| ApiError::upstream(error.into()))?;
                    (ladder, true)
                }
            },
            PlaybackScope::Preview => (
                site.public_media(&selection.series, &episode.id)
                    .await
                    .map_err(ApiError::upstream)?,
                false,
            ),
        };
        let source = sources
            .clone()
            .select_with_codec(maximum, selection.quality, prefer_avc)
            .ok_or_else(|| ApiError::bad_request("本集暂未提供所选清晰度"))?;
        let source_is_avc = sources.is_avc(&source);
        let client = match source.scope {
            PlaybackScope::Full => app.full_media.clone(),
            PlaybackScope::Preview => app.site.media_client.clone(),
        };
        let remote = RemoteMp4::open_source(client, &source)
            .await
            .map_err(ApiError::upstream)?;
        let compatible_source = sources.avc_alternative(&source);
        (
            MediaSource::Remote(Arc::new(remote)),
            source,
            compatible_source,
            source_is_avc,
            registered_source,
        )
    };

    let token = Uuid::new_v4();
    let mut sessions = app.sessions.lock().await;
    if authorization != app.account.authorization().await.0 {
        return Err(ApiError::gone());
    }
    sessions.retain(|row| row.last_used.elapsed().as_secs() < 3600);
    if sessions.len() == MAX_SESSIONS
        && let Some((index, _)) = sessions
            .iter()
            .enumerate()
            .min_by_key(|(_, row)| row.last_used)
    {
        sessions.remove(index);
    }
    let cached = media.is_cached();
    let direct_url = direct_url_for(app.listen_mode, &media, &source);
    let recoverable = compatible_source.is_some()
        || registered_source
        || matches!(scope, PlaybackScope::Preview)
        || media.can_recover(&source);
    let upcoming: Vec<PrefetchKey> = detail
        .episodes
        .iter()
        .skip(current_index + 1)
        .filter(|row| row.available && row.full == matches!(scope, PlaybackScope::Full))
        .map(|row| {
            PrefetchKey::new(
                authorization,
                &selection.series,
                &row.id,
                scope,
                prefer_avc,
            )
        })
        .collect();
    sessions.push_back(Session {
        token,
        series: detail.series,
        episode: episode.id,
        number: episode.number,
        episode_count,
        account_revision: authorization,
        last_cloud_upload: None,
        danmaku_cursors: VecDeque::new(),
        media,
        fmp4: Arc::new(OnceCell::new()),
        source: source.clone(),
        compatible_source,
        avc: source_is_avc,
        registered_source,
        scope: source.scope,
        cancel: CancellationToken::new(),
        last_sequence: 0,
        last_used: Instant::now(),
    });
    drop(sessions);

    if direct_url.is_none() {
        app.prefetch.schedule(
            key,
            upcoming,
            PrefetchContext {
                registered: app.registered.clone(),
                site,
                sources: app.sources.clone(),
                full_media: app.full_media.clone(),
                account: app.account.clone(),
                account_revision: authorization,
                maximum_quality: maximum,
                prefer_avc,
            },
        );
    }

    Ok(Json(Playback {
        recoverable,
        compatible: false,
        cached,
        token,
        quality: source.quality,
        qualities: source.qualities,
        scope: source.scope,
        direct_url,
    }))
}

#[derive(Deserialize)]
struct RecoveryRequest {
    #[serde(default)]
    decoder: bool,
}

async fn recover(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
    choice: Option<Json<RecoveryRequest>>,
) -> ApiResult<Json<Playback>> {
    let _permit = tokio::time::timeout(Duration::from_secs(5), app.prepares.acquire())
        .await
        .ok()
        .and_then(|res| res.ok())
        .ok_or_else(|| {
            ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "正在打开其他分集，请稍后重试".to_owned(),
            )
        })?;
    let (
        media,
        source,
        mut compatible_source,
        cancel,
        series_id,
        episode,
        scope,
        source_is_avc,
        registered_source,
    ) = {
        let sessions = app.sessions.lock().await;
        let current = sessions
            .iter()
            .find(|row| row.token == token)
            .ok_or_else(ApiError::gone)?;
        (
            current.media.clone(),
            current.source.clone(),
            current.compatible_source.clone(),
            current.cancel.clone(),
            current.series.id.clone(),
            current.episode.clone(),
            current.scope,
            current.avc,
            current.registered_source,
        )
    };
    let decoder = choice.is_some_and(|choice| choice.decoder);
    let requested_quality = source.quality;
    if decoder && compatible_source.is_none() && registered_source && !source_is_avc {
        let preferred = [requested_quality];
        let ladder = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ApiError::gone()),
            result = app
                .registered
                .ladder_for(&episode, &preferred, true) => result.ok(),
        };
        if let Some(ladder) = ladder
            && let Some(candidate) = ladder
                .clone()
                .select_with_codec(requested_quality, None, true)
            && ladder.is_avc(&candidate)
            && candidate.url != source.url
        {
            compatible_source = Some(candidate);
        }
    }
    let client = match scope {
        PlaybackScope::Full => app.full_media.clone(),
        PlaybackScope::Preview => app.site.media_client.clone(),
    };
    let primary_attempt = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ApiError::gone()),
        result = recover_source(&media, source, compatible_source, client.clone(), decoder) => result,
    };
    let (media, source, compatible) = match primary_attempt {
        Ok(ok) => ok,
        Err(initial_error) => {
            // Re-resolve a fresh signed URL ladder (e.g. when a cached or long-lived
            // playback URL expired or had no distinct backup_url).
            let fresh = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ApiError::gone()),
                result = resolve_fresh_recovery(
                    &app,
                    &series_id,
                    &episode,
                    scope,
                    registered_source,
                    requested_quality,
                    decoder || source_is_avc || app.listen_mode,
                    decoder,
                    client,
                ) => result,
            };
            fresh.map_err(|_| ApiError::upstream(initial_error))?
        }
    };
    let mut sessions = app.sessions.lock().await;
    let current = sessions
        .iter()
        .find(|row| row.token == token)
        .ok_or_else(ApiError::gone)?;
    if current.account_revision != app.account.authorization().await.0 {
        return Err(ApiError::gone());
    }
    let next = Session {
        token: Uuid::new_v4(),
        series: current.series.clone(),
        episode: current.episode.clone(),
        number: current.number,
        episode_count: current.episode_count,
        account_revision: current.account_revision,
        last_cloud_upload: current.last_cloud_upload,
        danmaku_cursors: VecDeque::new(),
        media: MediaSource::Remote(Arc::new(media)),
        fmp4: Arc::new(OnceCell::new()),
        source,
        compatible_source: None,
        avc: compatible || source_is_avc,
        registered_source,
        scope: current.scope,
        cancel: CancellationToken::new(),
        last_sequence: 0,
        last_used: Instant::now(),
    };
    let direct_url = direct_url_for(app.listen_mode, &next.media, &next.source);
    let playback = Playback {
        recoverable: false,
        compatible,
        cached: false,
        token: next.token,
        quality: next.source.quality,
        qualities: next.source.qualities.clone(),
        scope: next.scope,
        direct_url,
    };
    if sessions.len() == MAX_SESSIONS
        && let Some((index, _)) = sessions
            .iter()
            .enumerate()
            .filter(|(_, row)| row.token != token)
            .min_by_key(|(_, row)| row.last_used)
    {
        sessions.remove(index);
    }
    sessions.push_back(next);
    Ok(Json(playback))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_fresh_recovery(
    app: &App,
    series_id: &str,
    episode: &str,
    scope: PlaybackScope,
    registered_source: bool,
    quality: u16,
    prefer_avc: bool,
    decoder: bool,
    client: reqwest::Client,
) -> Result<(RemoteMp4, SelectedSource, bool)> {
    let ladder = match scope {
        PlaybackScope::Full if registered_source => {
            app.registered
                .ladder_for(episode, &[quality], prefer_avc)
                .await?
        }
        PlaybackScope::Preview => {
            app.account_site()
                .await
                .public_media(series_id, episode)
                .await?
        }
        PlaybackScope::Full => anyhow::bail!("当前播放源不支持刷新地址"),
    };
    let selected = ladder
        .clone()
        .select_with_codec(quality, None, prefer_avc)
        .context("未能重新匹配播放清晰度")?;
    let compatible = decoder && ladder.is_avc(&selected);
    let media = RemoteMp4::open_source(client, &selected).await?;
    Ok((media, selected, compatible))
}

async fn recover_source(
    media: &MediaSource,
    primary: SelectedSource,
    mut compatible: Option<SelectedSource>,
    client: reqwest::Client,
    decoder: bool,
) -> Result<(RemoteMp4, SelectedSource, bool)> {
    if decoder && let Some(candidate) = compatible.take() {
        match RemoteMp4::open_source(client.clone(), &candidate).await {
            Ok(media) => return Ok((media, candidate, true)),
            Err(error) if !media.can_recover(&primary) => return Err(error),
            Err(_) => {}
        }
    }
    let recovered = match media {
        MediaSource::Remote(remote) => remote.recover(&primary).await,
        MediaSource::Cached(_) => RemoteMp4::open_source(client.clone(), &primary).await,
    };
    match recovered {
        Ok(media) => Ok((media, primary, false)),
        Err(error) => {
            let candidate = compatible.ok_or(error)?;
            let media = RemoteMp4::open_source(client, &candidate).await?;
            Ok((media, candidate, true))
        }
    }
}

async fn next_season(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
) -> ApiResult<Json<Option<hongguo_playback::social::RelatedWork>>> {
    let (series, cancel) = {
        let sessions = app.sessions.lock().await;
        let current = sessions
            .iter()
            .find(|row| row.token == token)
            .ok_or_else(ApiError::gone)?;
        if current.number != current.episode_count || current.scope != PlaybackScope::Full {
            return Ok(Json(None));
        }
        (current.series.clone(), current.cancel.clone())
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ApiError::gone()),
        result = app.social.next_season(&series) => result.map(Json).map_err(ApiError::upstream),
    }
}

async fn stop(State(app): State<App>, RoutePath(token): RoutePath<Uuid>) -> StatusCode {
    app.sessions
        .lock()
        .await
        .retain(|session| session.token != token);
    StatusCode::NO_CONTENT
}

async fn progress(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
    Json(position): Json<WatchPosition>,
) -> ApiResult<StatusCode> {
    let mut sessions = app.sessions.lock().await;
    let session = sessions
        .iter_mut()
        .find(|session| session.token == token)
        .ok_or_else(ApiError::gone)?;
    if position.sequence <= session.last_sequence {
        return Ok(StatusCode::NO_CONTENT);
    }
    position
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let sequence = position.sequence;
    let (series, episode, number, scope) = (
        session.series.clone(),
        session.episode.clone(),
        session.number,
        session.scope,
    );
    let upload = scope == PlaybackScope::Full
        && position.sync
        && position.position >= 500
        && app
            .store
            .preferences()
            .is_ok_and(|prefs| prefs.cloud_progress)
        && (position.flush
            || session
                .last_cloud_upload
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(15)));
    let row = upload.then(|| hongguo_playback::social::CloudProgress {
        series: series.clone(),
        episode: episode.clone(),
        number,
        position: position.position,
        duration: position.duration,
        completed: position.completed,
        episode_count: session.episode_count,
        updated_at: crate::library::now_ms(),
    });
    let store = app.store.clone();
    tokio::task::spawn_blocking(move || store.record(&series, &episode, number, &position, scope))
        .await
        .context("无法保存播放进度")
        .map_err(ApiError::storage)?
        .map_err(ApiError::storage)?;
    session.last_sequence = sequence;
    session.last_used = Instant::now();
    let revision = session.account_revision;
    if row.is_some() {
        session.last_cloud_upload = Some(session.last_used);
    }
    drop(sessions);
    if let Some(row) = row {
        cloud_library::queue_progress(app, revision, row).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn acquire_reader_permit(
    app: &App,
    media: &MediaSource,
    method: &Method,
    cancel: &CancellationToken,
) -> ApiResult<Option<tokio::sync::OwnedSemaphorePermit>> {
    // Local cached files and HEAD metadata probes do not open upstream CDN streams,
    // so they must never starve or block behind remote reader slots.
    if *method == Method::HEAD || media.is_cached() {
        return Ok(None);
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ApiError::gone()),
        acquired = tokio::time::timeout(
            Duration::from_secs(5),
            app.readers.clone().acquire_owned(),
        ) => {
            let permit = acquired
                .ok()
                .and_then(|res| res.ok())
                .ok_or_else(|| {
                    ApiError(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "视频缓冲繁忙，请重试".to_owned(),
                    )
                })?;
            Ok(Some(permit))
        }
    }
}

async fn video(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (media, cancel) = {
        let mut sessions = app.sessions.lock().await;
        let session = sessions
            .iter_mut()
            .find(|session| session.token == token)
            .ok_or_else(ApiError::gone)?;
        session.last_used = Instant::now();
        (session.media.clone(), session.cancel.clone())
    };
    let permit = acquire_reader_permit(&app, &media, &method, &cancel).await?;
    media::serve(&media, method, headers, cancel, permit)
        .await
        .map_err(ApiError::upstream)
}

async fn session_fmp4(
    app: &App,
    token: Uuid,
) -> ApiResult<(MediaSource, Arc<fmp4::Fmp4Index>, CancellationToken)> {
    let (media, cell, cancel) = {
        let mut sessions = app.sessions.lock().await;
        let session = sessions
            .iter_mut()
            .find(|session| session.token == token)
            .ok_or_else(ApiError::gone)?;
        session.last_used = Instant::now();
        (
            session.media.clone(),
            session.fmp4.clone(),
            session.cancel.clone(),
        )
    };
    let index = cell
        .get_or_try_init(|| async {
            let _permit = acquire_reader_permit(app, &media, &Method::GET, &cancel).await?;
            fmp4::Fmp4Index::open(&media, cancel.clone())
                .await
                .map(Arc::new)
                .map_err(ApiError::upstream)
        })
        .await?
        .clone();
    Ok((media, index, cancel))
}

async fn fmp4_manifest(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
) -> ApiResult<Json<fmp4::Fmp4Manifest>> {
    let (_, index, _) = session_fmp4(&app, token).await?;
    Ok(Json(index.manifest().clone()))
}

async fn fmp4_init(
    State(app): State<App>,
    RoutePath(token): RoutePath<Uuid>,
) -> ApiResult<Response> {
    let (_, index, _) = session_fmp4(&app, token).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "video/mp4"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(index.init_segment().to_vec()),
    )
        .into_response())
}

async fn fmp4_segment(
    State(app): State<App>,
    RoutePath((token, index_no)): RoutePath<(Uuid, usize)>,
) -> ApiResult<Response> {
    let (media, index, cancel) = session_fmp4(&app, token).await?;
    let _permit = acquire_reader_permit(&app, &media, &Method::GET, &cancel).await?;
    let bytes = index
        .render_segment(index_no, &media, cancel)
        .await
        .map_err(ApiError::upstream)?;
    Ok((
        [
            (header::CONTENT_TYPE, "video/mp4"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(bytes),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_origin_validation_matches_host_and_rejects_cross_origin() {
        assert!(origin_matches_host(
            "http://101.96.229.102:7701",
            "101.96.229.102:7701"
        ));
        assert!(origin_matches_host(
            "https://tv.example.com",
            "tv.example.com"
        ));
        assert!(origin_matches_host(
            "https://tv.example.com",
            "tv.example.com:443"
        ));
        assert!(origin_matches_host("http://[::1]:7701", "[::1]:7701"));
        assert!(!origin_matches_host(
            "http://101.96.229.102:7702",
            "101.96.229.102:7701"
        ));
        assert!(!origin_matches_host(
            "https://evil.example",
            "101.96.229.102:7701"
        ));
        assert!(!origin_matches_host("null", "101.96.229.102:7701"));
        assert!(!origin_matches_host(
            "http://101.96.229.102:7701",
            "evil@101.96.229.102:7701"
        ));
    }

    #[tokio::test]
    async fn listen_mode_serves_root_and_enforces_same_origin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_with_listen(dir.path(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("listen server starts");
        assert!(server.url.ends_with('/'));

        let client = reqwest::Client::new();
        let root = client.get(&server.url).send().await.expect("root request");
        assert_eq!(root.status(), StatusCode::OK);
        let html = root.text().await.expect("root html");
        assert!(html.contains("<!doctype html>") || html.contains("<!DOCTYPE html>"));

        let origin = server.url.trim_end_matches('/');
        let app = client
            .get(format!("{}api/app", server.url))
            .header(header::ORIGIN, origin)
            .send()
            .await
            .expect("same-origin api/app");
        assert_eq!(app.status(), StatusCode::OK);

        let blocked = client
            .get(format!("{}api/app", server.url))
            .header(header::ORIGIN, "https://evil.example")
            .send()
            .await
            .expect("cross-origin api/app");
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn accepts_gzip_parses_quality_values_and_case() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_gzip(&headers));

        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br, gzip, deflate"));
        assert!(accepts_gzip(&headers));

        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("GZIP;q=0.5"));
        assert!(accepts_gzip(&headers));

        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=0, br"));
        assert!(!accepts_gzip(&headers));

        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        assert!(!accepts_gzip(&headers));
    }

    #[tokio::test]
    async fn direct_url_only_allows_unencrypted_referer_free_https_in_listen_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cached_path = dir.path().join("cached.mp4");
        std::fs::write(&cached_path, [0u8; 64]).expect("write cached");
        let cached_media = MediaSource::Cached(Arc::new(crate::media::CachedFile::new(
            cached_path,
            64,
        )));

        let mut fixture = [0u8; 64];
        fixture[4..8].copy_from_slice(b"ftyp");
        let mock = Router::new().route(
            "/clip.mp4",
            get(move |headers: HeaderMap| async move {
                let raw = headers[header::RANGE].to_str().unwrap();
                let part = hongguo_playback::range::ByteRange::from_header(raw, 64).unwrap();
                Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "video/mp4")
                    .header(header::CONTENT_RANGE, part.content_range(64))
                    .body(Body::from(
                        fixture[part.start as usize..=part.end as usize].to_vec(),
                    ))
                    .unwrap()
            }),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let http_url = reqwest::Url::parse(&format!(
            "http://{}/clip.mp4",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });

        let remote_http = MediaSource::Remote(Arc::new(
            RemoteMp4::open(reqwest::Client::new(), http_url.clone(), None)
                .await
                .unwrap(),
        ));
        let base_source = SelectedSource {
            url: http_url.clone(),
            backup_url: None,
            referer: None,
            quality: 1080,
            qualities: vec![720, 1080],
            scope: PlaybackScope::Full,
            key: None,
        };
        // Non-HTTPS remote URL must not be exposed as direct_url.
        assert_eq!(direct_url_for(true, &remote_http, &base_source), None);
        // Cached local file must not be exposed as direct_url.
        assert_eq!(direct_url_for(true, &cached_media, &base_source), None);
        // Desktop mode must not return direct_url.
        assert_eq!(direct_url_for(false, &remote_http, &base_source), None);
        // Encrypted or referer-gated sources must never return direct_url.
        let mut encrypted = base_source.clone();
        encrypted.key = Some([1u8; 16]);
        assert_eq!(direct_url_for(true, &remote_http, &encrypted), None);
        let mut with_referer = base_source.clone();
        with_referer.referer = Some(reqwest::Url::parse("https://hongguoduanju.com/").unwrap());
        assert_eq!(direct_url_for(true, &remote_http, &with_referer), None);

        task.abort();
    }

    #[tokio::test]
    async fn listen_mode_serves_gzip_for_static_and_api_and_skips_binary() {
        use std::io::Read;

        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_with_listen(dir.path(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("listen server starts");

        // Disable automatic decompression in reqwest so we inspect the raw wire response.
        let client = reqwest::Client::builder()
            .no_gzip()
            .no_brotli()
            .build()
            .expect("client");

        // 1. Static JS with Accept-Encoding: gzip -> compressed, Vary: Accept-Encoding, Listen CSP allows https media-src.
        let js_gz = client
            .get(format!("{}app.js", server.url))
            .header(header::ACCEPT_ENCODING, "gzip, deflate")
            .send()
            .await
            .expect("app.js gzip");
        assert_eq!(js_gz.status(), StatusCode::OK);
        assert_eq!(
            js_gz.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert!(
            js_gz.headers().get(header::VARY).and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding"))
        );
        assert!(
            js_gz.headers().get(header::CONTENT_SECURITY_POLICY).and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("media-src 'self' blob: https:"))
        );
        let gz_bytes = js_gz.bytes().await.expect("gz bytes");
        let mut decoder = flate2::read::GzDecoder::new(&gz_bytes[..]);
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).expect("gunzip");
        assert_eq!(decoded, include_bytes!("../ui/app.js"));
        assert!(gz_bytes.len() < decoded.len() / 2);

        // 2. Static JS without gzip -> uncompressed raw body.
        let js_plain = client
            .get(format!("{}app.js", server.url))
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .expect("app.js plain");
        assert_eq!(js_plain.status(), StatusCode::OK);
        assert!(js_plain.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(js_plain.bytes().await.unwrap(), &include_bytes!("../ui/app.js")[..]);

        // 3. API JSON >= 256 bytes -> gzipped (populate recent searches so /api/search/recent > 256B).
        for idx in 0..16 {
            let payload = serde_json::json!({ "q": format!("测试压缩短剧标题编号-{idx:02}-abcdefghijklmno") }).to_string();
            let post_res = client
                .post(format!("{}api/search/recent", server.url))
                .header(header::CONTENT_TYPE, "application/json")
                .body(payload)
                .send()
                .await
                .expect("remember search");
            assert!(post_res.status().is_success());
        }
        let api_gz = client
            .get(format!("{}api/search/recent", server.url))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("api/search/recent gzip");
        assert_eq!(api_gz.status(), StatusCode::OK);
        assert_eq!(
            api_gz.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert!(
            api_gz.headers().get(header::VARY).and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding"))
        );
        let api_gz_bytes = api_gz.bytes().await.expect("api gz bytes");
        let mut api_decoder = flate2::read::GzDecoder::new(&api_gz_bytes[..]);
        let mut api_decoded = Vec::new();
        api_decoder.read_to_end(&mut api_decoded).expect("api gunzip");
        let api_json: serde_json::Value = serde_json::from_slice(&api_decoded).expect("valid json");
        assert!(api_json.as_array().is_some_and(|items| items.len() >= 10));

        // 4. Static HTML (index.html > 1.7 KB) -> gzipped.
        let html_gz = client
            .get(&server.url)
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("index.html gzip");
        assert_eq!(html_gz.status(), StatusCode::OK);
        assert_eq!(
            html_gz.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip")
        );

        // 5. Binary PNG -> never gzipped.
        let png = client
            .get(format!("{}logo.png", server.url))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("logo.png");
        assert_eq!(png.status(), StatusCode::OK);
        assert!(png.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(png.bytes().await.unwrap(), &include_bytes!("../../assets/brand/logo-pixel.png")[..]);
    }
}
