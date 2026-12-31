#![forbid(unsafe_code)]

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Extension, Path, Query, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use streamforge_core::{
    Code, Error,
    model::{Artifact, Job, JobRequest, MediaInfo, QualitySelection, QualitySelectionReason},
};
use streamforge_engine::Engine;
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Semaphore,
};
use tokio_util::io::ReaderStream;
use utoipa::{
    Modify, OpenApi, ToSchema,
    openapi::security::{ApiKey, ApiKeyValue, Http as HttpAuth, HttpAuthScheme, SecurityScheme},
};
use utoipa_swagger_ui::SwaggerUi;
use uuid::Uuid;

type ApiResult<T> = std::result::Result<T, ApiError>;
struct ApiError(Error);
impl From<Error> for ApiError {
    fn from(value: Error) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self.0.code {
            Code::InvalidInput => StatusCode::BAD_REQUEST,
            Code::Unauthorized => StatusCode::UNAUTHORIZED,
            Code::NotFound => StatusCode::NOT_FOUND,
            Code::Conflict | Code::ResourceChanged => StatusCode::CONFLICT,
            Code::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Code::LimitExceeded => StatusCode::PAYLOAD_TOO_LARGE,
            Code::Unsupported | Code::SignatureRequired => StatusCode::UNPROCESSABLE_ENTITY,
            Code::BlockedDestination | Code::AccessRestricted => StatusCode::FORBIDDEN,
            Code::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Code::UpstreamRejected | Code::LinksExpired => StatusCode::BAD_GATEWAY,
            Code::UpstreamUnavailable
            | Code::UpstreamRateLimited
            | Code::DnsUnavailable
            | Code::RouteUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Code::Cancelled => StatusCode::CONFLICT,
            Code::MediaProcessing | Code::Storage | Code::Internal => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let retry_after = self.0.retry_after_seconds.map(|v| v.to_string());
        let mut response = (status, Json(self.0)).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if let Some(value) = retry_after.and_then(|v| HeaderValue::from_str(&v).ok()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        }
        response
    }
}

#[derive(Clone)]
struct Tenant(Arc<str>);

struct Bucket {
    tokens: f64,
    last: Instant,
}

struct App {
    engine: Arc<Engine>,
    keys: Vec<([u8; 32], Tenant)>,
    budgets: Mutex<HashMap<Arc<str>, Bucket>>,
    requests_per_minute: f64,
    events: Arc<Semaphore>,
    readers: Arc<Semaphore>,
}

struct Security;
impl Modify for Security {
    fn modify(&self, schema: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = &mut schema.components {
            components.add_security_scheme(
                "api_key",
                SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::new("x-api-key"))),
            );
            components.add_security_scheme(
                "bearer",
                SecurityScheme::Http(HttpAuth::new(HttpAuthScheme::Bearer)),
            );
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(extract, enqueue, jobs, status, cancel, events, file, live, ready, metrics),
    components(schemas(ExtractInput, JobRequest, Job, MediaInfo, Artifact, Error, QualitySelection, QualitySelectionReason)),
    modifiers(&Security),
    info(title = "StreamForge API", version = "1.0.0", description = "Authorized media extraction and persistent download jobs")
)]
struct Docs;

pub fn router(engine: Arc<Engine>) -> Router {
    let cfg = engine.config();
    let keys = cfg
        .api_keys
        .iter()
        .map(|(tenant, key)| {
            (
                Sha256::digest(key.as_bytes()).into(),
                Tenant(Arc::from(tenant.as_str())),
            )
        })
        .collect();
    let app = Arc::new(App {
        engine: engine.clone(),
        keys,
        budgets: Mutex::new(HashMap::new()),
        requests_per_minute: f64::from(cfg.limits.rate_per_minute),
        events: Arc::new(Semaphore::new(cfg.limits.max_sse_clients)),
        readers: Arc::new(Semaphore::new(cfg.limits.max_file_readers)),
    });
    let protected = Router::new()
        .route("/api/v1/extract", post(extract))
        .route("/api/v1/jobs", post(enqueue).get(jobs))
        .route("/api/v1/jobs/{id}", get(status))
        .route("/api/v1/jobs/{id}/cancel", post(cancel))
        .route("/api/v1/jobs/{id}/events", get(events))
        .route("/api/v1/jobs/{id}/files/{artifact}", get(file))
        .route("/metrics", get(metrics))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .route_layer(middleware::from_fn_with_state(app.clone(), authenticate));
    Router::new()
        .merge(protected)
        .route("/healthz", get(live))
        .route("/readyz", get(ready))
        .merge(SwaggerUi::new("/docs").url("/openapi.json", Docs::openapi()))
        .fallback(|| async { ApiError(Error::new(Code::NotFound, "Route not found")) })
        .with_state(app)
}

fn auth_key(headers: &HeaderMap) -> Option<&str> {
    let direct = headers.get("x-api-key");
    let bearer = headers.get(header::AUTHORIZATION);
    let value = match (direct, bearer) {
        (Some(key), None) => key.to_str().ok(),
        (None, Some(key)) => {
            let (scheme, key) = key.to_str().ok()?.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(key)
        }
        _ => None,
    }?;
    ((16..=256).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(value)
}

async fn authenticate(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> ApiResult<Response> {
    let key = auth_key(request.headers()).ok_or_else(unauthorized)?;
    let digest: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let mut matched = None;
    for (expected, tenant) in &app.keys {
        if bool::from(digest.ct_eq(expected)) {
            matched = Some(tenant.clone());
        }
    }
    let tenant = matched.ok_or_else(unauthorized)?;
    let limited = {
        let mut budgets = app.budgets.lock().map_err(|_| Error::internal())?;
        let now = Instant::now();
        let capacity = app.requests_per_minute.min(30.0);
        let b = budgets.entry(tenant.0.clone()).or_insert(Bucket {
            tokens: capacity,
            last: now,
        });
        b.tokens = (b.tokens
            + now.duration_since(b.last).as_secs_f64() * app.requests_per_minute / 60.0)
            .min(capacity);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            false
        } else {
            true
        }
    };
    if limited {
        return Err(Error::new(Code::RateLimited, "Tenant request rate limit reached").into());
    }
    request.extensions_mut().insert(tenant);
    let start = Instant::now();
    let method = request.method().clone();
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    tracing::info!(%method, status = response.status().as_u16(), elapsed_ms = start.elapsed().as_millis() as u64, "API request");
    Ok(response)
}

fn unauthorized() -> Error {
    Error::new(Code::Unauthorized, "A valid API key is required")
}

fn parse_body<T>(value: std::result::Result<Json<T>, JsonRejection>) -> ApiResult<T> {
    value.map(|Json(body)| body).map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Error::limit("The API request exceeds 32 KiB").into()
        } else {
            Error::invalid("Expected valid application/json matching the request schema").into()
        }
    })
}

fn parse_id(raw: &str) -> ApiResult<Uuid> {
    raw.parse()
        .map_err(|_| Error::new(Code::NotFound, "Job not found").into())
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct ExtractInput {
    url: String,
}

#[utoipa::path(post, path="/api/v1/extract", request_body=ExtractInput,
    responses((status=200,description="Media metadata and formats",body=MediaInfo),(status=400,body=Error),(status=401,body=Error),(status=403,body=Error),(status=429,body=Error),(status=502,body=Error)),
    security(("api_key"=[]),("bearer"=[])))]
async fn extract(
    State(app): State<Arc<App>>,
    body: std::result::Result<Json<ExtractInput>, JsonRejection>,
) -> ApiResult<Json<MediaInfo>> {
    let body = parse_body(body)?;
    Ok(Json(app.engine.extract(&body.url).await?))
}

#[utoipa::path(post, path="/api/v1/jobs", request_body=JobRequest,
    params(("Idempotency-Key"=Option<String>,Header,description="Tenant-scoped duplicate prevention")),
    responses((status=202,description="Accepted",body=Job),(status=200,description="Idempotent replay",body=Job),(status=400,body=Error),(status=401,body=Error),(status=409,body=Error),(status=429,body=Error)),
    security(("api_key"=[]),("bearer"=[])))]
async fn enqueue(
    State(app): State<Arc<App>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    body: std::result::Result<Json<JobRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let key = headers
        .get("idempotency-key")
        .map(|v| {
            v.to_str()
                .ok()
                .filter(|s| (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()))
                .ok_or_else(|| Error::invalid("Invalid Idempotency-Key"))
        })
        .transpose()?;
    let request = parse_body(body)?;
    let (job, inserted) = app.engine.enqueue(&tenant.0, &request, key).await?;
    let location = HeaderValue::from_str(&format!("/api/v1/jobs/{}", job.id))
        .map_err(|_| Error::internal())?;
    let status = if inserted {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, [(header::LOCATION, location)], Json(job)).into_response())
}

#[derive(Deserialize)]
struct Pagination {
    limit: Option<u32>,
    offset: Option<u32>,
}

#[utoipa::path(get, path="/api/v1/jobs",
    params(("limit"=Option<u32>,Query,description="1-100 (default 30)"),("offset"=Option<u32>,Query,description="Zero-based offset")),
    responses((status=200,description="Tenant jobs",body=[Job]),(status=400,body=Error),(status=401,body=Error)),
    security(("api_key"=[]),("bearer"=[])))]
async fn jobs(
    State(app): State<Arc<App>>,
    Extension(t): Extension<Tenant>,
    Query(query): Query<Pagination>,
) -> ApiResult<Json<Vec<Job>>> {
    Ok(Json(
        app.engine
            .list(&t.0, query.limit.unwrap_or(30), query.offset.unwrap_or(0))
            .await?,
    ))
}

#[utoipa::path(get, path="/api/v1/jobs/{id}", params(("id"=Uuid,Path)),
    responses((status=200,description="Job state",body=Job),(status=401,body=Error),(status=404,body=Error)),
    security(("api_key"=[]),("bearer"=[])))]
async fn status(
    State(app): State<Arc<App>>,
    Extension(t): Extension<Tenant>,
    Path(id): Path<String>,
) -> ApiResult<Json<Job>> {
    Ok(Json(app.engine.get(&t.0, parse_id(&id)?).await?))
}

#[utoipa::path(post, path="/api/v1/jobs/{id}/cancel", params(("id"=Uuid,Path)),
    responses((status=200,description="Job cancelled or cancellation requested",body=Job),(status=401,body=Error),(status=404,body=Error),(status=409,body=Error)),
    security(("api_key"=[]),("bearer"=[])))]
async fn cancel(
    State(app): State<Arc<App>>,
    Extension(t): Extension<Tenant>,
    Path(id): Path<String>,
) -> ApiResult<Json<Job>> {
    Ok(Json(app.engine.cancel(&t.0, parse_id(&id)?).await?))
}

#[utoipa::path(get, path="/api/v1/jobs/{id}/events", params(("id"=Uuid,Path)),
    responses((status=200,description="SSE snapshot, progress and terminal events",content_type="text/event-stream"),(status=401,body=Error),(status=404,body=Error),(status=429,body=Error)),
    security(("api_key"=[]),("bearer"=[])))]
async fn events(
    State(app): State<Arc<App>>,
    Extension(t): Extension<Tenant>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = parse_id(&id)?;
    let initial = app.engine.get(&t.0, id).await?;
    let permit = app
        .events
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::new(Code::RateLimited, "Too many active event clients"))?;
    let engine = app.engine.clone();
    let stop = engine.stop_token();
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut next = initial;
        let mut last = String::new();
        while let Ok(payload) = serde_json::to_string(&next) {
            if payload != last {
                let kind = if last.is_empty() { "snapshot" } else if next.state.terminal() { "terminal" } else { "progress" };
                yield Ok::<_, Infallible>(Event::default().event(kind).data(&payload));
                last = payload;
            }
            if next.state.terminal() { break; }
            tokio::select! {
                () = stop.cancelled() => break,
                () = tokio::time::sleep(Duration::from_millis(650)) => {}
            }
            match engine.get(&t.0, id).await {
                Ok(job) => next = job,
                Err(_) => {
                    yield Ok::<_, Infallible>(Event::default().event("error").data("{\"code\":\"stream_closed\"}"));
                    break;
                }
            }
        }
    };
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keepalive"),
        )
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

#[utoipa::path(get, path="/api/v1/jobs/{id}/files/{artifact}",
    params(("id"=Uuid,Path),("artifact"=String,Path),("Range"=Option<String>,Header,description="One bytes range")),
    responses((status=200,description="Attachment",content_type="application/octet-stream"),
    (status=206,description="Partial attachment",content_type="application/octet-stream"),(status=401,body=Error),(status=404,body=Error),(status=416,description="Unusable byte range")),
    security(("api_key"=[]),("bearer"=[])))]
async fn file(
    State(app): State<Arc<App>>,
    Extension(t): Extension<Tenant>,
    Path((id, artifact)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let permit = app
        .readers
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::new(Code::RateLimited, "Too many active file readers"))?;
    let mut reader = app.engine.file(&t.0, parse_id(&id)?, &artifact).await?;
    let len = reader.info.bytes;
    let (code, start, end) = if let Some(value) = headers.get(header::RANGE) {
        if let Some((a, b)) = value.to_str().ok().and_then(|v| byte_range(v, len)) {
            (StatusCode::PARTIAL_CONTENT, a, b)
        } else {
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .map_err(|_| Error::internal())?);
        }
    } else {
        (StatusCode::OK, 0, len.saturating_sub(1))
    };
    if start > 0 {
        reader
            .file
            .file
            .seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(Error::from)?;
    }
    let count = if len > 0 { end - start + 1 } else { 0 };
    let stop = app.engine.stop_token();
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut source = ReaderStream::with_capacity(reader.file.take(count), 64 * 1024);
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                chunk = source.next() => match chunk {
                    Some(chunk) => yield chunk,
                    None => break,
                }
            }
        }
    };
    let mut response = Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, &reader.info.content_type)
        .header(header::CONTENT_LENGTH, count)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", reader.info.name),
        )
        .header(header::ACCEPT_RANGES, "bytes")
        .header("x-content-type-options", "nosniff");
    if code == StatusCode::PARTIAL_CONTENT {
        response = response.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    response
        .body(Body::from_stream(stream))
        .map_err(|_| Error::internal().into())
}

fn byte_range(value: &str, len: u64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let count = end.parse::<u64>().ok()?.min(len);
        return (count > 0).then_some((len - count, len - 1));
    }
    let start = start.parse().ok()?;
    let end = if end.is_empty() {
        len - 1
    } else {
        end.parse::<u64>().ok()?.min(len - 1)
    };
    (start <= end).then_some((start, end))
}

#[utoipa::path(get,path="/healthz",responses((status=200,description="Process is alive")))]
async fn live() -> &'static str {
    "ok\n"
}

#[utoipa::path(get,path="/readyz",responses((status=200,description="Database and workers ready"),(status=503,description="Not ready")))]
async fn ready(State(app): State<Arc<App>>) -> Response {
    if tokio::time::timeout(Duration::from_secs(2), app.engine.ready())
        .await
        .unwrap_or(false)
    {
        (StatusCode::OK, "ready\n").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready\n").into_response()
    }
}

#[utoipa::path(get,path="/metrics",responses((status=200,description="Prometheus metrics; admin tenant only"),(status=401,body=Error),(status=403,body=Error)),security(("api_key"=[]),("bearer"=[])))]
async fn metrics(
    State(app): State<Arc<App>>,
    Extension(t): Extension<Tenant>,
) -> ApiResult<Response> {
    if t.0.as_ref() != "admin" {
        return Err(Error::new(Code::AccessRestricted, "Metrics require an admin API key").into());
    }
    let text = app.engine.metrics().await?;
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_ranges_are_single_and_bounded() {
        assert_eq!(byte_range("bytes=2-100", 8), Some((2, 7)));
        assert_eq!(byte_range("bytes=0-", 8), Some((0, 7)));
        assert_eq!(byte_range("bytes=-3", 8), Some((5, 7)));
        assert_eq!(byte_range("bytes=0-1,4-5", 8), None);
        assert_eq!(byte_range("bytes=8-", 8), None);
        assert_eq!(byte_range("bytes=-0", 8), None);
    }
}
