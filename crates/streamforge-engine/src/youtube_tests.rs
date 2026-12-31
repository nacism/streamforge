// The same extractor, queue, downloader, and FFprobe as production. The only
// substitution is a private loopback origin injected at compile-time in tests.
use super::*;
use axum::{
    Router,
    extract::{Path as AxPath, Query, State as AxState},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::process::Command;

const REFRESH: &str = "Refreshed01";
const SAME: &str = "Unchanged01";
const LOST: &str = "PinnedGone1";
const EXPIRED_TWICE: &str = "ExpireTwo01";
const CANCEL: &str = "CancelRef01";
const HTML: &str = "HtmlSample1";
const BOGUS_MP4: &str = "BogusMP4001";
const WRONG_DURATION: &str = "Duration001";
const LOGIN: &str = "LoginNeed01";
const FALLBACK: &str = "InnerTube01";
const CONFIG_MISSING: &str = "ConfigMiss1";
const CONFIG_BAD: &str = "ConfigBad01";
const CONFIG_CONFLICT: &str = "ConfigDup01";
const SABR_ONLY: &str = "SabrOnly001";
const SABR_EMPTY: &str = "SabrNone001";
const SABR_DIRECT: &str = "SabrDirect1";
const DRM_EMPTY: &str = "DrmEmpty001";
const DRM_DATA: &str = "DrmData0001";
const DRM_SKIPPED: &str = "DrmSkip0001";
const SABR_REASON: &str = "sabr_only_protocol_not_supported";
const RELOAD_ONCE: &str = "ReloadOnce1";
const RELOAD_PAGE: &str = "ReloadPage1";
const RELOAD_STAY: &str = "ReloadStay1";
const RELOAD_OTHER: &str = "ReloadOther";
const RELOAD_LOGIN: &str = "ReloadLogin";
const RELOAD_AGE: &str = "ReloadAge01";
const RELOAD_DRM: &str = "ReloadDrm01";
const RELOAD_EXTRA: &str = "ReloadExtra";
const RELOAD_MIXED_DRM: &str = "DenyMixed01";
const RELOAD_MIXED_SIG: &str = "DenySig0001";
const RELOAD_MIXED_EXTRA: &str = "DenyExtra01";
const RELOAD_NESTED_CONFLICT: &str = "DenyReason1";
const RELOAD_NESTED_DUPLICATE: &str = "ReloadDup01";
const RELOAD_REASON: &str = "The page needs to be reloaded.";
const SIGNATURE: &str = "Signature01";
const RATE: &str = "HttpStatus1";
const MALFORMED: &str = "NoPlayer000";
const LARGE: &str = "TooBigHTML1";
const CAP_UNKNOWN: &str = "CapUnknown1";
const CAP_HLS: &str = "CapHls00001";
const CHUNK: usize = 16_384;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("streamforge-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        // This is the unique directory allocated for this test instance.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    origin: String,
    old: Vec<u8>,
    new: Vec<u8>,
    watch: Mutex<HashMap<String, usize>>,
    player: AtomicU64,
    old_parts: AtomicU64,
    sabr_requests: AtomicU64,
}

impl Fixture {
    async fn start(old: Vec<u8>, new: Vec<u8>) -> (Arc<Self>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data = Arc::new(Self {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            old,
            new,
            watch: Mutex::new(HashMap::new()),
            player: AtomicU64::new(0),
            old_parts: AtomicU64::new(0),
            sabr_requests: AtomicU64::new(0),
        });
        let app = Router::new()
            .route("/watch", get(watch))
            .route("/youtubei/v1/player", post(player))
            .route("/stream/{name}", get(media))
            .route("/cap-hls/{name}", get(cap_hls))
            .with_state(data.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (data, task)
    }

    fn watches(&self, id: &str) -> usize {
        self.watch
            .lock()
            .unwrap()
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    fn format(&self, itag: u32, path: &str, bytes: Option<usize>) -> Value {
        let mut format = json!({
            "itag": itag,
            "mimeType": "video/mp4; codecs=\"avc1.42c00c\"",
            "url": format!("{}/stream/{path}", self.origin),
            "height": if itag == 18 { 144 } else { 720 },
        });
        if let Some(size) = bytes {
            format["contentLength"] = json!(size.to_string());
        }
        format
    }
}

fn player_document(id: &str, duration: u32, streams: Vec<Value>) -> Value {
    json!({
        "playabilityStatus":{"status":"OK"},
        "videoDetails":{
            "videoId":id,
            "title":"Synthetic YouTube fixture",
            "lengthSeconds":duration.to_string()
        },
        "streamingData":{"formats": streams}
    })
}

const CLIENT_VERSION: &str = "2.20261230.01.00";
const CONFIG: &str = r#"<script>ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.20261230.01.00"}},"INNERTUBE_CONTEXT_CLIENT_NAME":"13","INNERTUBE_CLIENT_VERSION":"2.20261230.01.00","STS":21000});</script>"#;
const MISSING_CONFIG: &str = r#"<script>ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB"}}});</script>"#;
const BAD_CONFIG: &str = r#"<script>ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.0"}},"INNERTUBE_CONTEXT_CLIENT_NAME":"bad","INNERTUBE_CLIENT_VERSION":"3.0","STS":-1});</script>"#;
const CONFLICT_CONFIG: &str = r#"<script>ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.0"}}});ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"3.0"}}});</script>"#;

fn denied(status: &str, reason: &str) -> Value {
    json!({"playabilityStatus":{"status":status,"reason":reason}})
}

fn reload_context(visit: usize) -> Value {
    json!({"client":{"clientName":"WEB","clientVersion":CLIENT_VERSION},"fixtureVisit":visit})
}

fn advertise_sabr(fixture: &Fixture, mut player: Value) -> Value {
    // This address must never be returned or requested as a media source.
    player["streamingData"]["serverAbrStreamingUrl"] =
        json!(format!("{}/stream/sabr-must-not-fetch?fixture-secret", fixture.origin));
    player
}

fn reload_watch_fixture(fixture: &Fixture, id: &str, visit: usize) -> Response {
    let mut video = if id == RELOAD_PAGE && visit == 1 {
        denied("UNPLAYABLE", RELOAD_REASON)
    } else {
        player_document(
            id,
            3,
            vec![json!({"itag":18,"mimeType":"video/mp4","height":144})],
        )
    };
    if visit == 1 {
        match id {
            RELOAD_MIXED_DRM => {
                video["streamingData"]["formats"][0]["drmTrackType"] = json!("fixture");
            }
            RELOAD_MIXED_SIG => {
                video["streamingData"]["formats"][0]["signatureCipher"] =
                    json!("url=https%3A%2F%2Fexample.googlevideo.com%2Fvideo&s=fixture-secret");
            }
            RELOAD_MIXED_EXTRA => {
                video["playabilityStatus"]["subreason"] = json!("fixture-secret");
            }
            _ => {}
        }
    }
    if matches!(id, SABR_ONLY | SABR_EMPTY | SABR_DIRECT) {
        if id == SABR_EMPTY {
            video["streamingData"]["formats"] = json!([]);
        }
        video = advertise_sabr(fixture, video);
    }
    match id {
        DRM_EMPTY => {
            video["streamingData"]["formats"] = json!([]);
            video["drmFamilies"] = json!(["fixture-secret"]);
        }
        DRM_DATA => {
            video = advertise_sabr(fixture, video);
        }
        DRM_SKIPPED => {
            // The protected entry has no MIME and cannot become a Stream.
            video["streamingData"]["formats"].as_array_mut().unwrap().push(
                json!({"itag":19,"drmTrackType":"fixture-secret"}),
            );
            video = advertise_sabr(fixture, video);
        }
        _ => {}
    }
    let config = json!({
        "INNERTUBE_CONTEXT":reload_context(visit),
        "INNERTUBE_CONTEXT_CLIENT_NAME":17,
        "INNERTUBE_CLIENT_VERSION":CLIENT_VERSION,
        "STS":21000 + visit
    });
    Html(format!(
        "<script>var ytInitialPlayerResponse = {video};</script><script>ytcfg.set({config});</script>"
    ))
    .into_response()
}

async fn watch(
    AxState(fixture): AxState<Arc<Fixture>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(id) = query.get("v") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let count = {
        let mut visits = fixture.watch.lock().unwrap();
        let count = visits.entry(id.clone()).or_default();
        *count += 1;
        *count
    };
    let video = match id.as_str() {
        RATE => return (
            StatusCode::TOO_MANY_REQUESTS, [("retry-after", "120")], "fixture rate limit",
        ).into_response(),
        LARGE => return Html("x".repeat(32_768)).into_response(),
        LOGIN => return Html(format!(
            r#"<script>ytInitialPlayerResponse={{"playabilityStatus":{{"status":"LOGIN_REQUIRED"}}}};</script>{CONFIG}"#,
        )).into_response(),
        FALLBACK => return Html(CONFIG).into_response(),
        CONFIG_MISSING => return Html(MISSING_CONFIG).into_response(),
        CONFIG_BAD => return Html(BAD_CONFIG).into_response(),
        CONFIG_CONFLICT => return Html(CONFLICT_CONFIG).into_response(),
        RELOAD_ONCE | RELOAD_PAGE | RELOAD_STAY | RELOAD_OTHER | RELOAD_LOGIN | RELOAD_AGE
        | RELOAD_DRM | RELOAD_EXTRA | RELOAD_MIXED_DRM | RELOAD_MIXED_SIG | RELOAD_MIXED_EXTRA
        | RELOAD_NESTED_CONFLICT | RELOAD_NESTED_DUPLICATE | SABR_ONLY | SABR_EMPTY
        | SABR_DIRECT | DRM_EMPTY | DRM_DATA | DRM_SKIPPED =>
            return reload_watch_fixture(&fixture, id, count),
        MALFORMED => return Html("<script>ytInitialPlayerResponse={broken;</script>").into_response(),
        SIGNATURE => player_document(id, 3, vec![json!({
            "itag":18, "mimeType":"video/mp4; codecs=\"avc1\"",
            "signatureCipher":"url=https%3A%2F%2Fexample.googlevideo.com%2Fvideo&s=not-usable"
        })]),
        REFRESH if count == 1 => player_document(id, 3, vec![fixture.format(18, "old", Some(fixture.old.len()))]),
        REFRESH => player_document(id, 3, vec![
            fixture.format(23, "new", Some(fixture.new.len())),
            fixture.format(18, "new", Some(fixture.new.len())),
        ]),
        SAME => player_document(id, 3, vec![fixture.format(18, "expired", None)]),
        LOST if count > 1 => player_document(id, 3, vec![fixture.format(23, "new", None)]),
        LOST => player_document(id, 3, vec![fixture.format(18, "expired", None)]),
        EXPIRED_TWICE if count > 1 => player_document(id, 3, vec![fixture.format(18, "still-expired", None)]),
        EXPIRED_TWICE => player_document(id, 3, vec![fixture.format(18, "expired", None)]),
        CANCEL => {
            if count > 1 {
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
            player_document(id, 3, vec![fixture.format(18, "expired", None)])
        }
        HTML => player_document(id, 3, vec![fixture.format(18, "html", None)]),
        BOGUS_MP4 => player_document(id, 3, vec![fixture.format(18, "not-mp4", None)]),
        WRONG_DURATION => player_document(id, 100, vec![fixture.format(18, "new", Some(fixture.new.len()))]),
        CAP_UNKNOWN => player_document(id, 3, vec![fixture.format(18, "new", None)]),
        CAP_HLS => {
            let mut document = player_document(id, 3, vec![]);
            document["streamingData"]["hlsManifestUrl"] =
                json!(format!("{}/cap-hls/master.m3u8", fixture.origin));
            document
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Html(format!(
        "<script>var ytInitialPlayerResponse = {video};</script>"
    ))
    .into_response()
}

async fn player(
    AxState(fixture): AxState<Arc<Fixture>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    fixture.player.fetch_add(1, Ordering::Relaxed);
    let id = body["videoId"].as_str().unwrap();
    let referer = format!("{}/watch?v={id}", fixture.origin);
    assert_eq!(headers["origin"].to_str().unwrap(), fixture.origin.as_str());
    assert_eq!(headers["referer"].to_str().unwrap(), referer.as_str());
    assert_eq!(
        headers["user-agent"].to_str().unwrap(),
        concat!("StreamForge/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(headers["accept-encoding"].to_str().unwrap(), "identity");
    assert_eq!(headers["content-type"].to_str().unwrap(), "application/json");
    for name in ["authorization", "cookie", "x-goog-visitor-id"] {
        assert!(!headers.contains_key(name), "{name}");
    }
    assert_eq!(body.as_object().unwrap().len(), 3);
    if id == FALLBACK {
        assert_eq!(headers["x-youtube-client-name"].to_str().unwrap(), "13");
        assert_eq!(headers["x-youtube-client-version"].to_str().unwrap(), CLIENT_VERSION);
        assert_eq!(body["context"], json!({"client":{"clientName":"WEB","clientVersion":CLIENT_VERSION}}));
        assert_eq!(
            body["playbackContext"]["contentPlaybackContext"],
            json!({"html5Preference":"HTML5_PREF_WANTS","signatureTimestamp":21000})
        );
        return axum::Json(player_document(
            FALLBACK,
            3,
            vec![fixture.format(18, "new", None)],
        ))
        .into_response();
    }
    if matches!(id, CONFIG_MISSING | CONFIG_BAD) {
        assert!(!headers.contains_key("x-youtube-client-name"));
        assert!(!headers.contains_key("x-youtube-client-version"));
        let context = if id == CONFIG_MISSING {
            json!({"client":{"clientName":"WEB"}})
        } else {
            json!({"client":{"clientName":"WEB","clientVersion":"2.0"}})
        };
        assert_eq!(body["context"], context);
        assert_eq!(
            body["playbackContext"]["contentPlaybackContext"],
            json!({"html5Preference":"HTML5_PREF_WANTS"})
        );
        return axum::Json(player_document(id, 3, vec![fixture.format(18, "new", None)]))
            .into_response();
    }
    let visit = fixture.watches(id);
    assert_eq!(headers["x-youtube-client-name"].to_str().unwrap(), "17");
    assert_eq!(headers["x-youtube-client-version"].to_str().unwrap(), CLIENT_VERSION);
    assert_eq!(
        body["playbackContext"]["contentPlaybackContext"],
        json!({"html5Preference":"HTML5_PREF_WANTS","signatureTimestamp":21000+visit})
    );
    assert_eq!(
        body["context"],
        reload_context(visit),
        "The player must use the context of the latest watch response"
    );
    let response = match id {
        SABR_ONLY => advertise_sabr(
            &fixture,
            player_document(
                id,
                3,
                vec![json!({"itag":18,"mimeType":"video/mp4","height":144})],
            ),
        ),
        SABR_EMPTY => advertise_sabr(&fixture, player_document(id, 3, vec![])),
        DRM_EMPTY | DRM_SKIPPED => advertise_sabr(
            &fixture,
            player_document(
                id,
                3,
                vec![
                    json!({"itag":18,"mimeType":"video/mp4"}),
                    json!({"itag":19,"mimeType":"video/mp4"}),
                ],
            ),
        ),
        DRM_DATA => {
            let mut video = advertise_sabr(&fixture, player_document(id, 3, vec![]));
            video["streamingData"]["licenseInfos"] = json!([{"label":"fixture-secret"}]);
            video
        }
        SABR_DIRECT => advertise_sabr(
            &fixture,
            player_document(id, 3, vec![fixture.format(18, "new", None)]),
        ),
        RELOAD_ONCE | RELOAD_NESTED_DUPLICATE | RELOAD_MIXED_DRM | RELOAD_MIXED_SIG
        | RELOAD_MIXED_EXTRA if visit > 1 => {
            player_document(id, 3, vec![fixture.format(18, "new", None)])
        }
        RELOAD_PAGE => player_document(id, 3, vec![fixture.format(18, "new", None)]),
        RELOAD_ONCE | RELOAD_STAY | RELOAD_MIXED_DRM | RELOAD_MIXED_SIG
        | RELOAD_MIXED_EXTRA => denied("UNPLAYABLE", RELOAD_REASON),
        RELOAD_NESTED_DUPLICATE => {
            let mut denied = denied("UNPLAYABLE", RELOAD_REASON);
            denied["playabilityStatus"]["errorScreen"] = json!({
                "playerErrorMessageRenderer":{"reason":{"runs":[
                    {"text":"The page needs to be "},{"text":"reloaded."}
                ]}}
            });
            denied
        }
        RELOAD_NESTED_CONFLICT => {
            let mut denied = denied("UNPLAYABLE", RELOAD_REASON);
            denied["playabilityStatus"]["errorScreen"] = json!({
                "playerErrorMessageRenderer":{"reason":{"simpleText":"fixture-secret"}}
            });
            denied
        }
        RELOAD_OTHER => denied("UNPLAYABLE", "The page needs to be reloaded. fixture-secret"),
        RELOAD_LOGIN => denied("LOGIN_REQUIRED", RELOAD_REASON),
        RELOAD_AGE => denied("AGE_CHECK_REQUIRED", RELOAD_REASON),
        RELOAD_DRM => {
            let mut denied = denied("UNPLAYABLE", RELOAD_REASON);
            denied["streamingData"] = json!({"formats":[{"itag":18,"drmTrackType":"fixture"}]});
            denied
        }
        RELOAD_EXTRA => {
            let mut denied = denied("UNPLAYABLE", RELOAD_REASON);
            denied["playabilityStatus"]["errorScreen"] = json!({
                "playerErrorMessageRenderer":{"subreason":{"simpleText":"fixture-secret"}}
            });
            denied
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    axum::Json(response).into_response()
}

async fn cap_hls(AxPath(name): AxPath<String>) -> Response {
    let text = match name.as_str() {
        "master.m3u8" => "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Audio\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=200000,AUDIO=\"a\"\nvideo.m3u8\n",
        "audio.m3u8" | "video.m3u8" => "#EXTM3U\n#EXT-X-TARGETDURATION:3\n#EXTINF:3,\n/stream/new\n#EXT-X-ENDLIST\n",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([("content-type", "application/vnd.apple.mpegurl")], text).into_response()
}

async fn media(
    AxState(fixture): AxState<Arc<Fixture>>,
    AxPath(name): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let html = b"<!doctype html><title>Synthetic error</title>";
    let bytes = match name.as_str() {
        "sabr-must-not-fetch" => {
            fixture.sabr_requests.fetch_add(1, Ordering::Relaxed);
            return StatusCode::FORBIDDEN.into_response();
        }
        "expired" | "still-expired" => return StatusCode::FORBIDDEN.into_response(),
        "html" => return ([("content-type", "text/html")], html.to_vec()).into_response(),
        "not-mp4" => return ([("content-type", "video/mp4")], html.to_vec()).into_response(),
        "old" => &fixture.old,
        "new" => &fixture.new,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if let Some((lo, hi)) = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'))
        .and_then(|(lo, hi)| Some((lo.parse::<usize>().ok()?, hi.parse::<usize>().ok()?)))
    {
        if hi >= bytes.len() || hi < lo {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        if name == "old" && lo != 0 {
            return StatusCode::FORBIDDEN.into_response();
        }
        if name == "old" && hi > lo {
            fixture.old_parts.fetch_add(1, Ordering::Relaxed);
        }
        return (
            StatusCode::PARTIAL_CONTENT,
            [
                ("content-type", "video/mp4".to_owned()),
                ("etag", "\"fixture-stable-etag\"".to_owned()),
                ("content-range", format!("bytes {lo}-{hi}/{}", bytes.len())),
            ],
            bytes[lo..=hi].to_vec(),
        )
            .into_response();
    }
    ([("content-type", "video/mp4")], bytes.clone()).into_response()
}

fn cfg(root: &Path) -> Config {
    let mut cfg = Config {
        data_dir: root.join("data"),
        ..Config::default()
    };
    cfg.api_keys
        .insert("fixture".into(), "non-production-fixture-key".into());
    cfg.limits.workers = 1;
    cfg.limits.per_tenant_running = 1;
    cfg.limits.max_metadata_bytes = 16_384;
    cfg.limits.segment_parallelism = 1;
    cfg.limits.range_chunk_bytes = CHUNK as u64;
    cfg.limits.job_timeout_seconds = 20;
    if let Some(value) = std::env::var_os("STREAMFORGE_FFMPEG") {
        cfg.media.ffmpeg = value.into();
    }
    if let Some(value) = std::env::var_os("STREAMFORGE_FFPROBE") {
        cfg.media.ffprobe = value.into();
    }
    cfg
}

async fn open(cfg: Config, fixture: &Fixture) -> Arc<Engine> {
    let http = Http::for_youtube_fixture(cfg.network.clone(), &fixture.origin).unwrap();
    Engine::open_with_http(cfg, CancellationToken::new(), http)
        .await
        .unwrap()
}

fn request(id: &str) -> JobRequest {
    serde_json::from_value(json!({"url": format!("https://youtu.be/{id}")})).unwrap()
}

async fn terminal(engine: &Engine, id: Uuid) -> Job {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let job = engine.get("fixture", id).await.unwrap();
            if job.state.terminal() {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("fixture job failed to finish")
}

#[tokio::test]
async fn metadata_extraction_distinguishes_failures_and_never_tries_to_override_a_deny() {
    let temp = Temp::new();
    let (fixture, server) = Fixture::start(vec![], vec![]).await;
    let engine = open(cfg(&temp.0), &fixture).await;
    for (id, code, stage) in [
        (LOGIN, Code::AccessRestricted, Stage::PlayerParse),
        (RATE, Code::UpstreamRateLimited, Stage::WatchFetch),
        (MALFORMED, Code::UpstreamRejected, Stage::PlayerParse),
        (LARGE, Code::LimitExceeded, Stage::WatchFetch),
    ] {
        let error = engine.extract(&request(id).url).await.unwrap_err();
        assert_eq!((error.code, error.stage), (code, Some(stage)));
        assert!(!error.retryable);
        if id == RATE {
            assert_eq!(error.upstream_status, Some(429));
            assert_eq!(error.retry_after_seconds, Some(120));
        }
    }
    assert_eq!(fixture.player.load(Ordering::Relaxed), 0);
    let response = engine
        .extract(&format!("https://www.youtube.com/shorts/{FALLBACK}"))
        .await
        .unwrap();
    assert_eq!(response.id.as_deref(), Some(FALLBACK));
    assert!(response.formats[0].available);
    assert_eq!(fixture.player.load(Ordering::Relaxed), 1);
    let workers = engine.spawn();
    let (job, _) = engine
        .enqueue("fixture", &request(SIGNATURE), None)
        .await
        .unwrap();
    let job = terminal(&engine, job.id).await;
    assert_eq!(job.state, State::Failed);
    assert_eq!(job.error.unwrap().code, Code::SignatureRequired);
    assert!(job.artifacts.is_empty());
    assert_eq!(fixture.watches(SIGNATURE), 1);
    workers.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn ordinary_web_request_and_sabr_only_metadata_are_safe() {
    let temp = Temp::new();
    let (fixture, server) = Fixture::start(vec![], vec![]).await;
    let engine = open(cfg(&temp.0), &fixture).await;

    for id in [CONFIG_MISSING, CONFIG_BAD, SABR_DIRECT] {
        let before = fixture.player.load(Ordering::Relaxed);
        let info = engine.extract(&request(id).url).await.unwrap();
        assert_eq!(info.id.as_deref(), Some(id));
        assert!(info.formats[0].available);
        assert!(info.unavailable_reason.is_none());
        assert_eq!(fixture.watches(id), 1);
        assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 1);
    }
    let before = fixture.player.load(Ordering::Relaxed);
    let error = engine.extract(&request(CONFIG_CONFLICT).url).await.unwrap_err();
    assert_eq!(error.code, Code::UpstreamRejected);
    assert_eq!(fixture.watches(CONFIG_CONFLICT), 1);
    assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 0);

    for (id, count) in [(SABR_ONLY, 1), (SABR_EMPTY, 0)] {
        let before = fixture.player.load(Ordering::Relaxed);
        let info = engine.extract(&request(id).url).await.unwrap();
        assert_eq!(info.unavailable_reason.as_deref(), Some(SABR_REASON));
        assert_eq!(info.formats.len(), count);
        assert!(info.formats.iter().all(|format| !format.available
            && format.unavailable_reason.as_deref() == Some(SABR_REASON)));
        assert!(!serde_json::to_string(&info).unwrap().contains("fixture-secret"));
        assert_eq!(fixture.watches(id), 1);
        assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 1);
    }

    // A richer SABR response cannot replace a protection diagnosis from the
    // watch page, nor can a richer watch hide a zero-format DRM player result.
    for (id, count) in [(DRM_EMPTY, 0), (DRM_DATA, 0), (DRM_SKIPPED, 1)] {
        let before = fixture.player.load(Ordering::Relaxed);
        let info = engine.extract(&request(id).url).await.unwrap();
        assert_eq!(info.formats.len(), count, "{id}");
        assert_eq!(info.unavailable_reason.as_deref(), Some("protected_stream"), "{id}");
        assert!(info.formats.iter().all(|format| !format.available
            && format.unavailable_reason.as_deref() != Some(SABR_REASON)));
        assert!(!serde_json::to_string(&info).unwrap().contains("fixture-secret"));
        assert_eq!(fixture.watches(id), 1);
        assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 1);
    }

    let workers = engine.spawn();
    for (id, ids) in [
        (DRM_EMPTY, vec![]),
        (DRM_DATA, vec![]),
        (DRM_SKIPPED, vec![]),
        (DRM_SKIPPED, vec!["18".into()]),
    ] {
        let mut requested = request(id);
        requested.format_ids = ids;
        let (queued, _) = engine.enqueue("fixture", &requested, None).await.unwrap();
        let failed = terminal(&engine, queued.id).await;
        assert_eq!(failed.state, State::Failed);
        assert_eq!(failed.attempts, 1);
        assert!(failed.artifacts.is_empty());
        assert!(failed.selected_formats.is_empty());
        let error = failed.error.unwrap();
        assert_eq!(error.code, Code::AccessRestricted, "{id}");
        assert_eq!(error.stage, Some(Stage::Selection), "{id}");
        assert!(!error.retryable);
        assert!(error.unsupported_reason.is_none());
        assert!(!serde_json::to_string(&error).unwrap().contains("fixture-secret"));
    }
    for (id, ids) in [
        (SABR_ONLY, vec![]),
        (SABR_ONLY, vec!["18".into()]),
        (SABR_EMPTY, vec![]),
    ] {
        let mut requested = request(id);
        requested.format_ids = ids;
        let (queued, _) = engine.enqueue("fixture", &requested, None).await.unwrap();
        let failed = terminal(&engine, queued.id).await;
        assert_eq!(failed.state, State::Failed);
        assert_eq!(failed.attempts, 1);
        assert!(failed.artifacts.is_empty());
        assert!(failed.selected_formats.is_empty());
        let error = failed.error.unwrap();
        assert_eq!(error.code, Code::Unsupported);
        assert_eq!(error.stage, Some(Stage::Selection));
        assert!(!error.retryable);
        let serialized = serde_json::to_value(error).unwrap();
        assert_eq!(serialized["unsupported_reason"], SABR_REASON);
        assert!(!serialized.to_string().contains("fixture-secret"));
    }
    assert_eq!(fixture.sabr_requests.load(Ordering::Relaxed), 0);
    workers.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn metadata_page_reload_is_exactly_once_and_uses_fresh_context() {
    let temp = Temp::new();
    let (fixture, server) = Fixture::start(vec![], vec![]).await;
    let engine = open(cfg(&temp.0), &fixture).await;

    // In one case the ordinary player requests a reload; in the other the
    // initial watch response does. Both require one fresh watch/context.
    for (id, player_calls) in [
        (RELOAD_ONCE, 2),
        (RELOAD_PAGE, 1),
        (RELOAD_NESTED_DUPLICATE, 2),
    ] {
        let before = fixture.player.load(Ordering::Relaxed);
        let info = engine.extract(&request(id).url).await.unwrap();
        assert_eq!(info.id.as_deref(), Some(id));
        assert!(info.formats[0].available);
        assert_eq!(fixture.watches(id), 2, "{id}");
        assert_eq!(
            fixture.player.load(Ordering::Relaxed) - before,
            player_calls,
            "{id}"
        );
    }

    // Exercise persistent refusal through the actual queue, so no worker
    // retry may turn the second access denial into a new reload cycle.
    let workers = engine.spawn();
    let before = fixture.player.load(Ordering::Relaxed);
    let (queued, _) = engine
        .enqueue("fixture", &request(RELOAD_STAY), None)
        .await
        .unwrap();
    let failed = terminal(&engine, queued.id).await;
    assert_eq!(failed.state, State::Failed);
    assert_eq!(failed.attempts, 1);
    assert!(failed.artifacts.is_empty());
    assert_eq!(fixture.watches(RELOAD_STAY), 2);
    assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 2);
    let error = failed.error.unwrap();
    assert_eq!(error.code, Code::AccessRestricted);
    assert_eq!(error.stage, Some(Stage::PlayerParse));
    assert!(!error.retryable);
    let serialized = serde_json::to_value(error).unwrap();
    assert_eq!(serialized["upstream_playability_status"], "UNPLAYABLE");
    assert_eq!(serialized["upstream_playability_reason"], RELOAD_REASON);

    // A similar but non-exact reason, account/age checks, and explicit
    // protection must remain terminal, even if they mention reloading.
    for id in [
        RELOAD_OTHER,
        RELOAD_LOGIN,
        RELOAD_AGE,
        RELOAD_DRM,
        RELOAD_EXTRA,
        RELOAD_NESTED_CONFLICT,
    ] {
        let before = fixture.player.load(Ordering::Relaxed);
        let error = engine.extract(&request(id).url).await.unwrap_err();
        assert_eq!(error.code, Code::AccessRestricted, "{id}");
        assert_eq!(error.stage, Some(Stage::PlayerParse), "{id}");
        assert!(!error.retryable, "{id}");
        assert_eq!(fixture.watches(id), 1, "{id}");
        assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 1, "{id}");
        let serialized = serde_json::to_value(error).unwrap();
        assert!(serialized.get("upstream_playability_status").is_none());
        assert!(serialized.get("upstream_playability_reason").is_none());
        assert!(!serialized.to_string().contains("fixture-secret"));
    }

    // A later clean-looking reload instruction must not erase the earlier
    // protection marker in an OK watch document. The fixture would offer a
    // synthetic stream on a second watch, which must never be attempted.
    for id in [RELOAD_MIXED_DRM, RELOAD_MIXED_SIG, RELOAD_MIXED_EXTRA] {
        let before = fixture.player.load(Ordering::Relaxed);
        let error = engine.extract(&request(id).url).await.unwrap_err();
        assert_eq!(error.code, Code::AccessRestricted, "{id}");
        assert_eq!(error.stage, Some(Stage::PlayerParse), "{id}");
        assert!(!error.retryable, "{id}");
        assert_eq!(fixture.watches(id), 1, "{id}");
        assert_eq!(fixture.player.load(Ordering::Relaxed) - before, 1, "{id}");
        // The second response's fixed diagnostic remains truthful, but does
        // not permit an extra watch because the earlier signal was retained.
        let serialized = serde_json::to_value(error).unwrap();
        assert_eq!(serialized["upstream_playability_status"], "UNPLAYABLE");
        assert_eq!(serialized["upstream_playability_reason"], RELOAD_REASON);
        assert!(!serialized.to_string().contains("fixture-secret"));
    }

    workers.shutdown().await;
    server.abort();
}

fn synthetic_video(p: &Path, ffmpeg: &Path, hue: &str) -> Vec<u8> {
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=176x144:rate=25",
            "-vf",
            hue,
            "-t",
            "3",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "1",
            "-movflags",
            "+faststart",
        ])
        .arg(p)
        .status()
        .expect("FFmpeg must be installed for this test");
    assert!(status.success());
    let bytes = std::fs::read(p).unwrap();
    assert!(bytes.len() > CHUNK * 2);
    bytes
}

#[tokio::test]
#[ignore = "requires FFmpeg and ffprobe; run cargo test -p streamforge-engine youtube_download -- --ignored"]
async fn youtube_download_refreshes_same_format_and_checks_the_final_media() {
    let temp = Temp::new();
    let config = cfg(&temp.0);
    let old = synthetic_video(&temp.0.join("old.mp4"), &config.media.ffmpeg, "hue=h=0");
    let new = synthetic_video(&temp.0.join("new.mp4"), &config.media.ffmpeg, "hue=h=95");
    assert_ne!(&old[..CHUNK], &new[..CHUNK]);
    let (fixture, server) = Fixture::start(old, new.clone()).await;
    let engine = open(config, &fixture).await;
    let workers = engine.spawn();
    let (queued, _) = engine
        .enqueue("fixture", &request(REFRESH), None)
        .await
        .unwrap();
    let finished = terminal(&engine, queued.id).await;
    assert_eq!(finished.state, State::Completed, "{:?}", finished.error);
    assert_eq!(finished.selected_formats[0].id, "18");
    assert_eq!(finished.attempts, 1);
    assert_eq!(fixture.watches(REFRESH), 2);
    assert_eq!(fixture.old_parts.load(Ordering::Relaxed), 1);
    use tokio::io::AsyncReadExt;
    let file = engine.file("fixture", finished.id, "media").await.unwrap();
    let report = file.info.media.unwrap();
    assert!(report.has_video && !report.has_audio);
    assert_eq!(report.video_codec.as_deref(), Some("h264"));
    let mut result = Vec::new();
    let mut read = file.file;
    read.read_to_end(&mut result).await.unwrap();
    assert_eq!(
        result, new,
        "old byte range must never be reused after a URL refresh"
    );
    drop(read);
    for (id, code, stage, attempts) in [
        (SAME, Code::LinksExpired, Stage::LinkRefresh, 2),
        (LOST, Code::ResourceChanged, Stage::LinkRefresh, 2),
        (EXPIRED_TWICE, Code::LinksExpired, Stage::MediaFetch, 2),
        (HTML, Code::UpstreamRejected, Stage::MediaFetch, 1),
        (BOGUS_MP4, Code::MediaProcessing, Stage::Verification, 1),
        (
            WRONG_DURATION,
            Code::MediaProcessing,
            Stage::Verification,
            1,
        ),
    ] {
        let (queued, _) = engine.enqueue("fixture", &request(id), None).await.unwrap();
        let failed = terminal(&engine, queued.id).await;
        assert_eq!(failed.state, State::Failed, "{id}");
        let error = failed.error.unwrap();
        assert_eq!((error.code, error.stage), (code, Some(stage)), "{id}");
        assert_eq!(failed.attempts, 1, "{id}");
        assert_eq!(fixture.watches(id), attempts, "{id}");
        assert!(failed.artifacts.is_empty());
    }
    let (queued, _) = engine
        .enqueue("fixture", &request(CANCEL), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.watches(CANCEL) < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    engine.cancel("fixture", queued.id).await.unwrap();
    assert_eq!(terminal(&engine, queued.id).await.state, State::Cancelled);
    workers.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn explicit_native_job_limit_holds_with_missing_media_size_metadata() {
    // Opaque local data: the Range probe must reject the transfer before
    // downloading or passing a file to FFprobe.
    let temp = Temp::new();
    let (fixture, server) = Fixture::start(vec![], vec![0u8; CHUNK]).await;
    let engine = open(cfg(&temp.0), &fixture).await;
    let workers = engine.spawn();
    let mut req = request(CAP_UNKNOWN);
    req.format_ids = vec!["18".into()];
    req.max_output_bytes = Some(1024);
    let (queued, _) = engine.enqueue("fixture", &req, None).await.unwrap();
    let result = terminal(&engine, queued.id).await;
    assert_eq!(result.state, State::Failed);
    let error = result.error.unwrap();
    assert_eq!((error.code, error.stage), (Code::LimitExceeded, Some(Stage::MediaFetch)));
    assert!(result.artifacts.is_empty());
    assert_eq!(result.selected_formats[0].id, "18");
    workers.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn native_manifest_limit_is_shared_across_audio_and_video_renditions() {
    // Each synthetic rendition has CHUNK bytes. Only their sum exceeds the
    // requested limit, so the second transfer must stop before media processing.
    let temp = Temp::new();
    let (fixture, server) = Fixture::start(vec![], vec![0u8; CHUNK]).await;
    let engine = open(cfg(&temp.0), &fixture).await;
    let workers = engine.spawn();
    let mut req = request(CAP_HLS);
    req.format_ids = vec!["hls".into()];
    req.max_output_bytes = Some((CHUNK + 1024) as u64);
    let (queued, _) = engine.enqueue("fixture", &req, None).await.unwrap();
    let result = terminal(&engine, queued.id).await;
    assert_eq!(result.state, State::Failed);
    let error = result.error.unwrap();
    assert_eq!((error.code, error.stage), (Code::LimitExceeded, Some(Stage::MediaFetch)));
    assert!(result.artifacts.is_empty());
    assert_eq!(result.selected_formats[0].id, "hls");
    workers.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn version_one_database_is_upgraded_and_keeps_the_chosen_format_across_recovery() {
    let temp = Temp::new();
    let path = temp.0.join("v1.sqlite3");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("PRAGMA user_version=1")
        .execute(&pool)
        .await
        .unwrap();
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO jobs(id,tenant,request,state,priority,created_at,updated_at,next_at,progress) VALUES (?,'fixture',?,'queued',0,1,1,1,?)")
        .bind(id.to_string())
        .bind(serde_json::to_string(&request(REFRESH)).unwrap())
        .bind(serde_json::to_string(&store::phase("queued")).unwrap())
        .execute(&pool).await.unwrap();
    pool.close().await;
    let store = Store::open(&path, cfg(&temp.0).limits).await.unwrap();
    assert!(
        store
            .get("fixture", id)
            .await
            .unwrap()
            .selected_formats
            .is_empty()
    );
    assert_eq!(store.claim().await.unwrap().unwrap().job.id, id);
    store
        .pin_formats(id, &[Format::new("18", Protocol::Http)], None)
        .await
        .unwrap();
    store.recover().await.unwrap();
    let recovered = store.claim().await.unwrap().unwrap();
    assert_eq!(recovered.job.id, id);
    assert_eq!(recovered.job.selected_formats[0].id, "18");
}

// A local direct transfer exercises real publication and queue transitions
// without executing FFmpeg or depending on any upstream site.
const FINALIZATION_MEDIA: &[u8] = b"streamforge synthetic finalization fixture bytes";

async fn finalization_fixture(
    temp: &Temp,
) -> (Config, Arc<Engine>, SqlitePool, Arc<AtomicU64>, JoinHandle<()>) {
    let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", source.local_addr().unwrap());
    let reads = Arc::new(AtomicU64::new(0));
    let app = Router::new()
        .route(
            "/payload.bin",
            get(|AxState(reads): AxState<Arc<AtomicU64>>| async move {
                reads.fetch_add(1, Ordering::Relaxed);
                ([("content-type", "application/octet-stream")], FINALIZATION_MEDIA)
            }),
        )
        .with_state(reads.clone());
    let server = tokio::spawn(async move { axum::serve(source, app).await.unwrap() });

    let mut config = cfg(&temp.0);
    config.network.loopback_fixture_origin = Some(origin);
    let engine = Engine::open(config.clone(), CancellationToken::new()).await.unwrap();
    let db = SqlitePool::connect_with(
        SqliteConnectOptions::new().filename(config.data_dir.join("queue.sqlite3")),
    )
    .await
    .unwrap();
    // Reject only the final transaction, not claims, reads or heartbeats.
    sqlx::raw_sql(
        "CREATE TRIGGER finalization_unavailable BEFORE UPDATE OF state ON jobs
         WHEN OLD.state='running' AND NEW.state IN ('completed','failed','cancelled')
         BEGIN SELECT RAISE(ABORT,'synthetic finalization failure'); END;",
    )
    .execute(&db)
    .await
    .unwrap();
    (config, engine, db, reads, server)
}

async fn job_with_stalled_finalization(engine: &Engine) -> Uuid {
    let origin = engine.config().network.loopback_fixture_origin.as_ref().unwrap();
    let request: JobRequest =
        serde_json::from_value(json!({"url": format!("{origin}/payload.bin")})).unwrap();
    let (job, _) = engine.enqueue("fixture", &request, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while engine.stalled_finalizations.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture did not reach a failed finalization");
    job.id
}

#[tokio::test]
async fn terminal_write_retries_keep_the_flight_and_the_published_bytes() {
    use tokio::io::AsyncReadExt;

    let temp = Temp::new();
    let (config, engine, db, reads, server) = finalization_fixture(&temp).await;
    let workers = engine.spawn();
    let id = job_with_stalled_finalization(&engine).await;
    let reads_before = reads.load(Ordering::Relaxed);
    assert!(reads_before > 0);

    // Stay impaired longer than the old three attempts, then restore writes.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!engine.ready().await);
    assert!(engine.jobs.lock().unwrap().contains_key(&id));
    let running = engine.get("fixture", id).await.unwrap();
    assert_eq!(running.state, State::Running);
    assert_eq!(running.progress.phase, "finalizing");
    assert!(engine.file("fixture", id, "media").await.is_err());
    assert_eq!(engine.store.metrics().await.unwrap().1, config.limits.reservation_bytes() as i64);

    sqlx::query("DROP TRIGGER finalization_unavailable").execute(&db).await.unwrap();
    let finished = terminal(&engine, id).await;
    assert_eq!(finished.state, State::Completed);
    assert_eq!(finished.attempts, 1);
    assert_eq!(reads.load(Ordering::Relaxed), reads_before);
    let mut content = Vec::new();
    let mut artifact = engine.file("fixture", id, "media").await.unwrap();
    artifact.file.read_to_end(&mut content).await.unwrap();
    assert_eq!(content.as_slice(), FINALIZATION_MEDIA);
    assert_eq!(engine.store.metrics().await.unwrap().1, FINALIZATION_MEDIA.len() as i64);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !engine.ready().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("engine did not recover readiness");

    drop(artifact);
    workers.shutdown().await;
    db.close().await;
    server.abort();
}

#[tokio::test]
async fn shutdown_defers_a_still_unwritable_outcome_to_startup_recovery() {
    let temp = Temp::new();
    let (config, engine, db, _, server) = finalization_fixture(&temp).await;
    let workers = engine.spawn();
    let id = job_with_stalled_finalization(&engine).await;
    tokio::time::timeout(
        FINALIZATION_SHUTDOWN_GRACE + Duration::from_secs(2),
        workers.shutdown(),
    )
    .await
    .expect("terminal persistence blocked shutdown");

    assert_eq!(engine.get("fixture", id).await.unwrap().state, State::Running);
    assert!(engine.file("fixture", id, "media").await.is_err());
    assert_eq!(
        fs::read(engine.root.join(id.to_string()).join("published/media.bin")).await.unwrap(),
        FINALIZATION_MEDIA,
    );
    sqlx::query("DROP TRIGGER finalization_unavailable").execute(&db).await.unwrap();
    db.close().await;
    drop(engine);

    let reopened = Engine::open(config, CancellationToken::new()).await.unwrap();
    let recovered = reopened.get("fixture", id).await.unwrap();
    assert_eq!(recovered.state, State::Queued);
    assert_eq!(recovered.attempts, 0);
    assert!(reopened.ready().await);
    server.abort();
}
