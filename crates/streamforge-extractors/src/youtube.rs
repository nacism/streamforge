use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue, ORIGIN, REFERER};
use serde_json::{Value, json};
use streamforge_core::{
    Code, Error, Result, Stage,
    error::{PROTECTED_STREAM_REASON, SABR_ONLY_REASON, SIGNATURE_REQUIRED_REASON},
    http::{Http, Scope, parse_url, youtube_input_host},
    model::{Caption, Format, MediaInfo, Protocol, Thumbnail},
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{Asset, CodecKind, Extracted, Extractor, Stream, codec_kind, container_from_mime};

pub struct Youtube;

const RELOAD_STATUS: &str = "UNPLAYABLE";
const RELOAD_REASON: &str = "The page needs to be reloaded.";

#[async_trait]
impl Extractor for Youtube {
    fn matches(&self, url: &Url) -> bool {
        youtube_input_host(url)
    }
    fn validate(&self, _: &Http, url: &Url) -> Result<()> {
        video_id(url)
            .map(|_| ())
            .map_err(|e| e.at(Stage::SourceValidation))
    }

    async fn extract(
        &self,
        http: &Http,
        url: Url,
        limit: usize,
        token: &CancellationToken,
    ) -> Result<Extracted> {
        let id = video_id(&url).map_err(|e| e.at(Stage::SourceValidation))?;
        let mut reload_blocked = false;
        let first = extract_once(http, &id, limit, token, &mut reload_blocked).await;
        if !reload_blocked && matches!(&first, Err(error) if reload_required(error)) {
            if token.is_cancelled() {
                return Err(Error::cancelled());
            }
            // One fresh watch and its own ordinary player context, never a
            // different client or a second reload after a repeated refusal.
            return extract_once(http, &id, limit, token, &mut reload_blocked).await;
        }
        first
    }
}

async fn extract_once(
    http: &Http,
    id: &str,
    limit: usize,
    token: &CancellationToken,
    reload_blocked: &mut bool,
) -> Result<Extracted> {
    let mut watch = http.youtube_page_url("/watch")?;
    watch.query_pairs_mut().append_pair("v", id);
    let (_, html) = http
        .get_bytes(watch.clone(), Scope::YoutubePage, limit, token)
        .await
        .map_err(|e| e.at(Stage::WatchFetch))?;
    let html = std::str::from_utf8(&html).map_err(|_| {
        Error::new(Code::UpstreamRejected, "YouTube watch page was not UTF-8")
            .at(Stage::PlayerParse)
    })?;
    let initial_player = find_initial(html);
    if initial_player.as_ref().is_some_and(blocks_reload) {
        // Preserve known access-protection signals from the raw watch document,
        // even when normal parsing only describes its streams as unavailable.
        *reload_blocked = true;
    }
    let initial = initial_player
        .ok_or_else(|| {
            Error::new(
                Code::UpstreamRejected,
                "YouTube did not return a usable watch player response",
            )
        })
        .and_then(|value| parse_player(http, &value, id))
        .map_err(|e| e.at(Stage::PlayerParse));
    match &initial {
        Ok(parsed) if usable(parsed) => return initial,
        // A deny is terminal for this watch attempt. The caller only
        // reloads the one exact, explicit page-reload instruction.
        Err(e) if matches!(e.code, Code::AccessRestricted | Code::NotFound) => return initial,
        _ => {}
    }
    let Some(config) = player_config(html) else {
        return initial;
    };
    // One normal data-only request with the exact context the page supplied.
    // No account cookies, alternate client identities, or execution of player JS.
    let mut endpoint = http.youtube_page_url("/youtubei/v1/player")?;
    if let Some(key) = config.api_key.as_deref() {
        endpoint.query_pairs_mut().append_pair("key", key);
    }
    let headers = config.headers(&watch).map_err(|e| e.at(Stage::PlayerRequest))?;
    let payload = config.body(id);
    let response = http
        .post_json(
            endpoint,
            Scope::YoutubePage,
            headers,
            &payload,
            token,
        )
        .await
        .map_err(|e| e.at(Stage::PlayerRequest))?;
    let bytes = Http::read_bytes(response, Scope::YoutubePage, limit, token)
        .await
        .map_err(|e| e.at(Stage::PlayerRequest))?;
    let parsed = serde_json::from_slice::<Value>(&bytes).map_err(|_| {
        Error::new(Code::UpstreamRejected, "Invalid YouTube player response")
            .at(Stage::PlayerParse)
    })?;
    if blocks_reload(&parsed) {
        *reload_blocked = true;
    }
    let result = parse_player(http, &parsed, id).map_err(|e| e.at(Stage::PlayerParse))?;
    // Preserve explicit protection before SABR before generic unavailable
    // formats, then prefer more metadata. Never discard an ordinary usable URL.
    match initial {
        Ok(previous)
            if !usable(&result)
                && (unavailable_rank(&previous), previous.streams.len())
                    > (unavailable_rank(&result), result.streams.len()) =>
        {
            Ok(previous)
        }
        _ => Ok(result),
    }
}

pub(crate) fn video_id(url: &Url) -> Result<String> {
    if !youtube_input_host(url) || url.port().is_some() {
        return Err(Error::invalid("Invalid YouTube URL"));
    }
    let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
    let candidate = match (url.host_str(), segments.as_slice()) {
        (Some("youtu.be"), [id] | [id, ""]) => Some((*id).to_owned()),
        (_, ["watch"] | ["watch", ""]) => url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned()),
        (_, ["shorts" | "live" | "embed", id] | ["shorts" | "live" | "embed", id, ""]) => {
            Some((*id).to_owned())
        }
        _ => None,
    };
    candidate
        .filter(|id| {
            id.len() == 11
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .ok_or_else(|| Error::invalid("Invalid or missing YouTube video ID"))
}

fn object_at(text: &str) -> Option<Value> {
    let mut items = serde_json::Deserializer::from_str(text.trim_start()).into_iter::<Value>();
    items.next()?.ok().filter(Value::is_object)
}

fn usable(extracted: &Extracted) -> bool {
    extracted.streams.iter().any(|s| s.url.is_some())
}

fn unavailable_rank(extracted: &Extracted) -> u8 {
    if matches!(
        extracted.info.unavailable_reason.as_deref(),
        Some(PROTECTED_STREAM_REASON | SIGNATURE_REQUIRED_REASON)
    ) || extracted.streams.iter().any(|stream| {
        matches!(
            stream.format.unavailable_reason.as_deref(),
            Some(PROTECTED_STREAM_REASON | SIGNATURE_REQUIRED_REASON)
        )
    }) {
        2
    } else if extracted.info.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON)
        || extracted
            .streams
            .iter()
            .any(|stream| stream.format.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON))
    {
        1
    } else {
        0
    }
}

fn find_initial(html: &str) -> Option<Value> {
    for (marker, separator) in [
        ("window[\"ytInitialPlayerResponse\"]", '='),
        ("window['ytInitialPlayerResponse']", '='),
        ("ytInitialPlayerResponse", '='),
        ("\"ytInitialPlayerResponse\"", ':'),
        ("\"playerResponse\"", ':'),
    ] {
        if let Some(result) = html.match_indices(marker).take(16).find_map(|(i, m)| {
            let text = html[i + m.len()..]
                .trim_start()
                .strip_prefix(separator)?
                .trim_start();
            // The assignment/property value can be a JSON object or a quoted
            // JSON string. Never interpret JavaScript or concatenate fragments.
            match serde_json::Deserializer::from_str(text)
                .into_iter::<Value>()
                .next()?
                .ok()?
            {
                value @ Value::Object(_) => Some(value),
                Value::String(data) => serde_json::from_str::<Value>(&data)
                    .ok()
                    .filter(Value::is_object),
                _ => None,
            }
        }) {
            return Some(result);
        }
    }
    None
}

struct PlayerConfig {
    context: Value,
    api_key: Option<String>,
    client_name: Option<String>,
    client_version: Option<String>,
    signature_timestamp: Option<u64>,
}

impl PlayerConfig {
    fn headers(&self, watch: &Url) -> Result<HeaderMap> {
        // The canonical watch URL is built from the trusted origin and
        // validated video id, not a redirect or an endpoint carrying a key.
        let mut headers = HeaderMap::new();
        headers.insert(
            ORIGIN,
            HeaderValue::from_str(&watch.origin().ascii_serialization())
                .map_err(|_| Error::internal())?,
        );
        headers.insert(
            REFERER,
            HeaderValue::from_str(watch.as_str()).map_err(|_| Error::internal())?,
        );
        if let Some(name) = &self.client_name {
            headers.insert(
                "x-youtube-client-name",
                HeaderValue::from_str(name).map_err(|_| Error::internal())?,
            );
        }
        if let Some(version) = &self.client_version {
            headers.insert(
                "x-youtube-client-version",
                HeaderValue::from_str(version).map_err(|_| Error::internal())?,
            );
        }
        Ok(headers)
    }

    fn body(&self, id: &str) -> Value {
        let mut playback = json!({"html5Preference":"HTML5_PREF_WANTS"});
        if let Some(sts) = self.signature_timestamp {
            // Public integer from this watch page only; no player JS or
            // transformation of any media signature.
            playback["signatureTimestamp"] = json!(sts);
        }
        json!({
            "videoId":id,
            "context":&self.context,
            "playbackContext":{"contentPlaybackContext":playback}
        })
    }
}

fn numeric_client_name(value: &Value) -> Option<String> {
    let number = if let Some(number) = value.as_u64() {
        number
    } else {
        let text = value.as_str()?;
        if text.is_empty() || text.len() > 10 || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse::<u64>().ok()?
    };
    (number > 0 && number <= u32::MAX as u64).then(|| number.to_string())
}

fn valid_client_version(value: &Value) -> Option<&str> {
    let version = value.as_str()?;
    (!version.is_empty()
        && version.len() <= 40
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
    .then_some(version)
}

fn player_config(html: &str) -> Option<PlayerConfig> {
    let mut config = serde_json::Map::new();
    let mut conflicts = std::collections::BTreeSet::new();
    for (i, marker) in html.match_indices("ytcfg.set(").take(32) {
        if let Some(Value::Object(map)) = object_at(&html[i + marker.len()..]) {
            for key in [
                "INNERTUBE_CONTEXT",
                "INNERTUBE_API_KEY",
                "INNERTUBE_CONTEXT_CLIENT_NAME",
                "INNERTUBE_CLIENT_VERSION",
                "STS",
            ] {
                let Some(value) = map.get(key) else {
                    continue;
                };
                if conflicts.contains(key) {
                    continue;
                }
                if let Some(previous) = config.get(key) {
                    if previous != value {
                        config.remove(key);
                        conflicts.insert(key);
                    }
                } else {
                    config.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
    // Never substitute another client, nor resolve conflicting page context.
    let context = config.remove("INNERTUBE_CONTEXT")?;
    if context.pointer("/client/clientName").and_then(Value::as_str) != Some("WEB") {
        return None;
    }
    let client_name = config
        .get("INNERTUBE_CONTEXT_CLIENT_NAME")
        .and_then(numeric_client_name);
    let client_version = context
        .pointer("/client/clientVersion")
        .and_then(valid_client_version)
        .filter(|version| {
            !conflicts.contains("INNERTUBE_CLIENT_VERSION")
                && config
                    .get("INNERTUBE_CLIENT_VERSION")
                    .is_none_or(|value| valid_client_version(value) == Some(*version))
        })
        .map(str::to_owned);
    let signature_timestamp = config
        .get("STS")
        .and_then(Value::as_u64)
        .filter(|sts| *sts > 0 && *sts < 100_000_000);
    let api_key = config
        .get("INNERTUBE_API_KEY")
        .and_then(Value::as_str)
        .filter(|key| key.len() <= 128)
        .map(str::to_owned);
    Some(PlayerConfig {
        context,
        api_key,
        client_name,
        client_version,
        signature_timestamp,
    })
}

fn reload_required(error: &Error) -> bool {
    error.code == Code::AccessRestricted
        && error.upstream_playability_status.as_deref() == Some(RELOAD_STATUS)
        && error.upstream_playability_reason.as_deref() == Some(RELOAD_REASON)
}

fn explicitly_protected(player: &Value) -> bool {
    let data = &player["streamingData"];
    protected_data(player)
        || protected_data(data)
        || ["formats", "adaptiveFormats"]
            .iter()
            .filter_map(|field| data.get(*field).and_then(Value::as_array))
            .flatten()
            .any(protected_data)
}

fn nonempty_denial_detail(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => items.iter().any(nonempty_denial_detail),
        Value::Object(fields) => fields.values().any(nonempty_denial_detail),
        _ => true,
    }
}

fn nested_reason_compatible(reason: &Value) -> bool {
    if !nonempty_denial_detail(reason) {
        return true;
    }
    if let Some(text) = reason.as_str() {
        return text == RELOAD_REASON;
    }
    let Some(object) = reason.as_object() else {
        return false;
    };
    if object.len() != 1 {
        return false;
    }
    if let Some(text) = reason.get("simpleText").and_then(Value::as_str) {
        return text == RELOAD_REASON;
    }
    let Some(runs) = reason.get("runs").and_then(Value::as_array) else {
        return false;
    };
    // Compare the rendered text, without exposing it or interpreting any
    // extra fields on a potentially contradictory renderer.
    let mut remaining = RELOAD_REASON;
    for run in runs {
        let Some(fields) = run.as_object() else {
            return false;
        };
        if fields.len() != 1 {
            return false;
        }
        let Some(text) = run.get("text").and_then(Value::as_str) else {
            return false;
        };
        let Some(rest) = remaining.strip_prefix(text) else {
            return false;
        };
        remaining = rest;
    }
    remaining.is_empty()
}

fn additional_denial(player: &Value) -> bool {
    [
        "/playabilityStatus/subreason",
        "/playabilityStatus/errorScreen/playerErrorMessageRenderer/subreason",
    ]
    .iter()
    .filter_map(|path| player.pointer(path))
    .any(nonempty_denial_detail)
        || player
            .pointer("/playabilityStatus/errorScreen/playerErrorMessageRenderer/reason")
            .is_some_and(|reason| !nested_reason_compatible(reason))
}

fn signature_protection(player: &Value) -> bool {
    let data = &player["streamingData"];
    ["formats", "adaptiveFormats"]
        .iter()
        .filter_map(|field| data.get(*field).and_then(Value::as_array))
        .flatten()
        .any(|entry| {
            ["signatureCipher", "cipher"]
                .iter()
                .filter_map(|field| entry.get(*field).and_then(Value::as_str))
                .any(|cipher| {
                    url::form_urlencoded::parse(cipher.as_bytes()).any(|(key, _)| key == "s")
                })
        })
}

fn blocks_reload(player: &Value) -> bool {
    explicitly_protected(player) || signature_protection(player) || additional_denial(player)
}

fn restricted(status: &str, player: &Value) -> Error {
    if status == RELOAD_STATUS
        && player
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            == Some(RELOAD_REASON)
        && !blocks_reload(player)
    {
        let mut error = Error::new(
            Code::AccessRestricted,
            "YouTube reported UNPLAYABLE: The page needs to be reloaded.",
        );
        // Fixed strings only, never raw upstream reason text or response data.
        error.upstream_playability_status = Some(RELOAD_STATUS.into());
        error.upstream_playability_reason = Some(RELOAD_REASON.into());
        return error;
    }
    let message = match status {
        "LOGIN_REQUIRED" | "AGE_CHECK_REQUIRED" | "CONTENT_CHECK_REQUIRED" => {
            "YouTube requires account or access verification for this video"
        }
        "LIVE_STREAM_OFFLINE" => "The YouTube broadcast is not available",
        _ => "YouTube did not grant playback for this video",
    };
    Error::new(Code::AccessRestricted, message)
}

fn has_nonempty_field(value: &Value, field: &str) -> bool {
    value
        .get(field)
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
}

fn sabr_without_ordinary_addresses(data: &Value) -> bool {
    // SABR is only a capability signal, never a URL to parse, retain or fetch.
    has_nonempty_field(data, "serverAbrStreamingUrl")
        && !["hlsManifestUrl", "dashManifestUrl"]
            .iter()
            .any(|field| has_nonempty_field(data, field))
        && !["formats", "adaptiveFormats"]
            .iter()
            .filter_map(|field| data.get(*field).and_then(Value::as_array))
            .flatten()
            .any(|entry| {
                ["url", "signatureCipher", "cipher"]
                    .iter()
                    .any(|field| has_nonempty_field(entry, field))
            })
}

fn parse_player(http: &Http, player: &Value, id: &str) -> Result<Extracted> {
    let status = player
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::new(
                Code::UpstreamRejected,
                "YouTube response lacks playability status",
            )
        })?;
    if status != "OK" {
        return Err(restricted(status, player));
    }
    let details = player.get("videoDetails").ok_or_else(|| {
        Error::new(
            Code::UpstreamRejected,
            "YouTube response lacks video metadata",
        )
    })?;
    if details.get("videoId").and_then(Value::as_str) != Some(id) {
        return Err(Error::new(
            Code::UpstreamRejected,
            "YouTube returned a different video",
        ));
    }
    let live = details.get("isLive").and_then(Value::as_bool) == Some(true);
    let streams_data = &player["streamingData"];
    let protected = protected_data(player) || protected_data(streams_data);
    // Inspect the raw response, including entries without a usable itag/MIME
    // and entries omitted by the bounded parser or duplicate-ID filtering.
    let protected_any = explicitly_protected(player);
    let signature_required = signature_protection(player);
    let sabr_only = !live
        && !protected_any
        && !signature_required
        && sabr_without_ordinary_addresses(streams_data);
    let mut streams = vec![];
    for kind in ["formats", "adaptiveFormats"] {
        if let Some(items) = streams_data.get(kind).and_then(Value::as_array) {
            for entry in items.iter().take(256) {
                if let Some(mut s) = parse_format(http, entry, kind == "formats", live, protected)
                    && !streams
                        .iter()
                        .any(|other: &Stream| other.format.id == s.format.id)
                {
                    // Do not relabel an explicit protection/signature reason.
                    if sabr_only
                        && s.format.unavailable_reason.as_deref() == Some("no_approved_stream_url")
                    {
                        s.format.unavailable_reason = Some(SABR_ONLY_REASON.into());
                    }
                    streams.push(s);
                }
            }
        }
    }
    for (field, format_id, protocol) in [
        ("hlsManifestUrl", "hls", Protocol::Hls),
        ("dashManifestUrl", "dash", Protocol::Dash),
    ] {
        if let Some(media_url) = media_url(http, streams_data.get(field).and_then(Value::as_str)) {
            let mut format = Format::new(format_id, protocol);
            if live || protected {
                format.available = false;
                format.unavailable_reason = Some(
                    if protected {
                        "protected_stream"
                    } else {
                        "live_manifest_not_supported"
                    }
                    .into(),
                );
            }
            streams.push(Stream {
                format,
                url: (!live && !protected).then_some(media_url),
                scope: Scope::YoutubeMedia,
            });
        }
    }
    let mut captions = vec![];
    let mut caption_info = vec![];
    if let Some(items) = player
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    {
        for (i, c) in items.iter().take(128).enumerate() {
            if let Some(url) = media_url(http, c.get("baseUrl").and_then(Value::as_str)) {
                let id = format!("caption-{i}");
                let language = bounded(c, "languageCode", 35).unwrap_or_else(|| "und".into());
                let label = c
                    .pointer("/name/simpleText")
                    .or_else(|| c.pointer("/name/runs/0/text"))
                    .and_then(Value::as_str)
                    .unwrap_or(&language)
                    .chars()
                    .take(120)
                    .collect();
                caption_info.push(Caption {
                    id: id.clone(),
                    language,
                    label,
                    automatic: c.get("kind").and_then(Value::as_str) == Some("asr"),
                });
                captions.push(Asset {
                    id,
                    url,
                    scope: Scope::YoutubeMedia,
                });
            }
        }
    }
    let mut thumbnails = vec![];
    let mut thumbs_info = vec![];
    if let Some(items) = details
        .pointer("/thumbnail/thumbnails")
        .and_then(Value::as_array)
    {
        let mut items: Vec<_> = items.iter().take(64).collect();
        items.sort_by_key(|t| std::cmp::Reverse(u32_value(t, "width").unwrap_or_default()));
        for (i, t) in items.into_iter().enumerate() {
            if let Some(url) = media_url(http, t.get("url").and_then(Value::as_str)) {
                let id = format!("thumbnail-{i}");
                thumbs_info.push(Thumbnail {
                    id: id.clone(),
                    width: u32_value(t, "width"),
                    height: u32_value(t, "height"),
                });
                thumbnails.push(Asset {
                    id,
                    url,
                    scope: Scope::YoutubeMedia,
                });
            }
        }
    }
    // Describe the overall lack of a playable stream using fixed safe values.
    // In particular, a protection signal must survive even with zero parsed
    // formats, without suppressing a genuinely usable ordinary stream.
    let unavailable_reason = if streams.iter().any(|stream| stream.url.is_some()) {
        None
    } else if protected_any {
        Some(PROTECTED_STREAM_REASON.into())
    } else if signature_required {
        Some(SIGNATURE_REQUIRED_REASON.into())
    } else if sabr_only {
        Some(SABR_ONLY_REASON.into())
    } else {
        None
    };
    Ok(Extracted {
        info: MediaInfo {
            platform: "youtube".into(),
            id: Some(id.to_owned()),
            title: bounded(details, "title", 500).unwrap_or_else(|| "YouTube video".into()),
            author: bounded(details, "author", 250),
            description: bounded(details, "shortDescription", 8_000),
            duration_seconds: number(details, "lengthSeconds").filter(|n| *n > 0),
            formats: streams.iter().map(|s| s.format.clone()).collect(),
            unavailable_reason,
            captions: caption_info,
            thumbnails: thumbs_info,
        },
        streams,
        captions,
        thumbnails,
    })
}

fn bounded(value: &Value, field: &str, limit: usize) -> Option<String> {
    Some(value.get(field)?.as_str()?.chars().take(limit).collect())
}

fn number(value: &Value, field: &str) -> Option<u64> {
    let raw = value.get(field)?;
    raw.as_u64().or_else(|| raw.as_str()?.parse().ok())
}

fn u32_value(value: &Value, field: &str) -> Option<u32> {
    number(value, field)?.try_into().ok()
}

fn media_url(http: &Http, value: Option<&str>) -> Option<Url> {
    let url = parse_url(value?).ok()?;
    http.validate_url(&url, Scope::YoutubeMedia).ok()?;
    Some(url)
}

fn protected_data(value: &Value) -> bool {
    ["drmFamilies", "drmTrackType", "licenseInfos"]
        .iter()
        .any(|field| {
            value
                .get(field)
                .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
        })
}

fn parse_format(
    http: &Http,
    entry: &Value,
    progressive: bool,
    live: bool,
    protected: bool,
) -> Option<Stream> {
    let id = entry.get("itag")?.as_u64()?;
    let mime = entry
        .get("mimeType")?
        .as_str()?
        .parse::<mime::Mime>()
        .ok()?;
    if !matches!(mime.type_(), mime::AUDIO | mime::VIDEO) {
        return None;
    }
    let mut format = Format::new(id.to_string(), Protocol::Http);
    format.width = u32_value(entry, "width");
    format.height = u32_value(entry, "height");
    format.fps = u32_value(entry, "fps");
    format.bitrate = number(entry, "bitrate");
    format.bytes = number(entry, "contentLength").filter(|n| *n > 0);
    format.mime_type = Some(mime.essence_str().to_owned());
    format.codecs = mime
        .get_param("codecs")
        .map(|v| {
            v.as_str()
                .split(',')
                .take(8)
                .map(|code| code.trim().chars().take(80).collect())
                .collect()
        })
        .unwrap_or_default();
    let audio_declared = mime.type_() == mime::AUDIO
        || entry.get("audioQuality").and_then(Value::as_str).is_some()
        || number(entry, "audioChannels").is_some_and(|n| n > 0)
        || format
            .codecs
            .iter()
            .any(|c| codec_kind(c) == CodecKind::Audio);
    format.has_audio = if audio_declared {
        Some(true)
    } else if progressive
        && (format.codecs.is_empty()
            || format
                .codecs
                .iter()
                .any(|c| codec_kind(c) == CodecKind::Unknown))
    {
        None
    } else {
        Some(false)
    };
    format.has_video = Some(mime.type_() == mime::VIDEO);
    format.container = container_from_mime(&mime, None).map(str::to_owned);
    let mut blocked = None;
    let url = if live {
        blocked = Some("live_stream_not_supported");
        None
    } else if protected || protected_data(entry) {
        blocked = Some("protected_stream");
        None
    } else if let Some(url) = media_url(http, entry.get("url").and_then(Value::as_str)) {
        Some(url)
    } else if let Some(c) = entry
        .get("signatureCipher")
        .or_else(|| entry.get("cipher"))
        .and_then(Value::as_str)
    {
        let pairs =
            url::form_urlencoded::parse(c.as_bytes()).collect::<std::collections::BTreeMap<_, _>>();
        if pairs.contains_key("s") {
            blocked = Some("signature_transformation_required");
            None
        } else {
            let mut direct = media_url(http, pairs.get("url").map(AsRef::as_ref));
            if let Some(u) = &mut direct
                && let Some(sig) = pairs.get("sig").or_else(|| pairs.get("signature"))
            {
                let param = pairs.get("sp").map_or("signature", AsRef::as_ref);
                let existing: Vec<_> = u
                    .query_pairs()
                    .filter(|(k, _)| k == param)
                    .map(|(_, v)| v.into_owned())
                    .collect();
                if !matches!(param, "sig" | "signature" | "lsig")
                    || sig.len() > 1024
                    || sig.is_empty()
                    || existing.len() > 1
                    || existing.first().is_some_and(|value| value != sig.as_ref())
                {
                    direct = None;
                } else if existing.is_empty() {
                    u.query_pairs_mut().append_pair(param, sig);
                }
            }
            direct.filter(|u| http.validate_url(u, Scope::YoutubeMedia).is_ok())
        }
    } else {
        None
    };
    format.available = url.is_some();
    if !format.available {
        format.unavailable_reason = Some(blocked.unwrap_or("no_approved_stream_url").into());
    }
    Some(Stream {
        format,
        url,
        scope: Scope::YoutubeMedia,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamforge_core::config::Network;

    #[test]
    fn stable_ids_and_embedded_json() {
        assert_eq!(
            video_id(&parse_url("https://youtu.be/AbcDEfghi_1").unwrap()).unwrap(),
            "AbcDEfghi_1"
        );
        assert!(video_id(&parse_url("https://www.youtube.com/shorts/wrong").unwrap()).is_err());
        let v = find_initial(r#"<script>var ytInitialPlayerResponse = {"text":"a } bracket","nested":{"a":1}};</script>"#).unwrap();
        assert_eq!(v["nested"]["a"], 1);
        let quoted =
            find_initial(r#"<script>window['ytInitialPlayerResponse']  = "{\"x\":1}";</script>"#)
                .unwrap();
        assert_eq!(quoted["x"], 1);
        assert!(find_initial("ytInitialPlayerResponse = {broken").is_none());
    }

    #[test]
    fn ordinary_web_request_uses_only_valid_same_page_fields() {
        let context = json!({
            "client":{"clientName":"WEB","clientVersion":"2.20261230.01.00"},
            "pageFixture":"unchanged"
        });
        let html = format!(
            "<script>ytcfg.set({});ytcfg.set({});</script>",
            json!({"INNERTUBE_CONTEXT":context}),
            json!({
                "INNERTUBE_CONTEXT_CLIENT_NAME":17,
                "INNERTUBE_CLIENT_VERSION":"2.20261230.01.00",
                "STS":21000
            })
        );
        let config = player_config(&html).unwrap();
        let watch = parse_url("https://www.youtube.com/watch?v=AbcDEfghi_1").unwrap();
        let headers = config.headers(&watch).unwrap();
        assert_eq!(headers["origin"].to_str().unwrap(), "https://www.youtube.com");
        assert_eq!(
            headers["referer"].to_str().unwrap(),
            "https://www.youtube.com/watch?v=AbcDEfghi_1"
        );
        assert_eq!(headers["x-youtube-client-name"].to_str().unwrap(), "17");
        assert_eq!(
            headers["x-youtube-client-version"].to_str().unwrap(),
            "2.20261230.01.00"
        );
        assert!(!headers.contains_key("authorization"));
        assert!(!headers.contains_key("cookie"));
        assert!(!headers.contains_key("x-goog-visitor-id"));
        assert_eq!(
            config.body("AbcDEfghi_1"),
            json!({
                "videoId":"AbcDEfghi_1",
                "context":context,
                "playbackContext":{"contentPlaybackContext":{
                    "html5Preference":"HTML5_PREF_WANTS","signatureTimestamp":21000
                }}
            })
        );
        assert_eq!(numeric_client_name(&json!("21")).as_deref(), Some("21"));
        for malformed in [json!(false), json!(0), json!(-1), json!(1.5), json!(" 2"), json!("2x")] {
            assert!(numeric_client_name(&malformed).is_none());
        }
    }

    #[test]
    fn web_config_missing_malformed_or_conflicting_fields_are_not_invented() {
        let watch = parse_url("https://www.youtube.com/watch?v=AbcDEfghi_1").unwrap();
        for html in [
            r#"ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB"}}});"#,
            r#"ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.0"}},"INNERTUBE_CONTEXT_CLIENT_NAME":"2x","INNERTUBE_CLIENT_VERSION":"3.0","STS":true});"#,
            r#"ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.0"}},"INNERTUBE_CONTEXT_CLIENT_NAME":12,"INNERTUBE_CLIENT_VERSION":"2.0","STS":21000});ytcfg.set({"INNERTUBE_CONTEXT_CLIENT_NAME":13,"INNERTUBE_CLIENT_VERSION":"3.0","STS":21001});"#,
            r#"ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.0\r\nBAD"}},"STS":"21000"});"#,
        ] {
            let config = player_config(html).unwrap();
            let headers = config.headers(&watch).unwrap();
            assert!(!headers.contains_key("x-youtube-client-name"));
            assert!(!headers.contains_key("x-youtube-client-version"));
            assert_eq!(
                config.body("AbcDEfghi_1")["playbackContext"]["contentPlaybackContext"],
                json!({"html5Preference":"HTML5_PREF_WANTS"})
            );
        }
        for html in [
            r#"ytcfg.set({"STS":21000});"#,
            r#"ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"OTHER"}}});"#,
            r#"ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2.0"}}});ytcfg.set({"INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"3.0"}}});"#,
        ] {
            assert!(player_config(html).is_none());
        }
    }

    #[test]
    fn sabr_metadata_is_terminal_unsupported_without_exposing_its_address() {
        use streamforge_core::model::JobRequest;
        let http = Http::new(Network::default()).unwrap();
        let fixture = json!({
            "playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":"AbcDEfghi_1","title":"Synthetic fixture","lengthSeconds":"3"},
            "streamingData":{
                "serverAbrStreamingUrl":"https://example.googlevideo.com/sabr?fixture-secret",
                "formats":[{"itag":18,"mimeType":"video/mp4"},{"itag":19,"mimeType":"video/mp4"}]
            }
        });
        let parsed = parse_player(&http, &fixture, "AbcDEfghi_1").unwrap();
        assert_eq!(parsed.info.unavailable_reason.as_deref(), Some(SABR_ONLY_REASON));
        assert_eq!(parsed.info.formats.len(), 2);
        for stream in &parsed.streams {
            assert!(stream.url.is_none());
            assert!(!stream.format.available);
            assert_eq!(stream.format.unavailable_reason.as_deref(), Some(SABR_ONLY_REASON));
        }
        let metadata = serde_json::to_string(&parsed.info).unwrap();
        assert!(!metadata.contains("fixture-secret"));
        assert!(!metadata.contains("serverAbrStreamingUrl"));
        let mut request: JobRequest =
            serde_json::from_value(json!({"url":"https://youtu.be/AbcDEfghi_1"})).unwrap();
        for ids in [vec![], vec!["18".into()]] {
            request.format_ids = ids;
            let error = parsed.select(&request).err().unwrap();
            assert_eq!(error.code, Code::Unsupported);
            assert!(!error.retryable);
            assert_eq!(serde_json::to_value(error).unwrap()["unsupported_reason"], SABR_ONLY_REASON);
        }
        request.format_ids.clear();

        let mut empty = fixture.clone();
        empty["streamingData"]["formats"] = json!([]);
        let parsed = parse_player(&http, &empty, "AbcDEfghi_1").unwrap();
        assert!(parsed.streams.is_empty());
        assert_eq!(parsed.info.unavailable_reason.as_deref(), Some(SABR_ONLY_REASON));
        assert_eq!(parsed.select(&request).err().unwrap().code, Code::Unsupported);

        let mut direct = fixture.clone();
        direct["streamingData"]["formats"][0]["url"] =
            json!("https://example.googlevideo.com/authorized-fixture");
        let parsed = parse_player(&http, &direct, "AbcDEfghi_1").unwrap();
        assert!(parsed.info.unavailable_reason.is_none());
        assert!(parsed.streams[0].url.is_some());

        let mut protected = fixture.clone();
        protected["streamingData"]["formats"][0]["drmTrackType"] = json!("fixture");
        let parsed = parse_player(&http, &protected, "AbcDEfghi_1").unwrap();
        assert_eq!(parsed.streams[0].format.unavailable_reason.as_deref(), Some("protected_stream"));
        assert_eq!(parsed.select(&request).err().unwrap().code, Code::AccessRestricted);

        let mut signature = fixture;
        signature["streamingData"]["formats"][0]["signatureCipher"] =
            json!("url=https%3A%2F%2Fexample.googlevideo.com%2Fvideo&s=not-usable");
        let parsed = parse_player(&http, &signature, "AbcDEfghi_1").unwrap();
        assert_eq!(
            parsed.streams[0].format.unavailable_reason.as_deref(),
            Some("signature_transformation_required")
        );
        assert_eq!(parsed.select(&request).err().unwrap().code, Code::SignatureRequired);
    }

    #[test]
    fn raw_protection_survives_skipped_formats_and_outranks_sabr() {
        use streamforge_core::model::JobRequest;
        let http = Http::new(Network::default()).unwrap();
        let base = json!({
            "playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":"AbcDEfghi_1","title":"Synthetic fixture"},
            "streamingData":{"serverAbrStreamingUrl":"https://example.googlevideo.com/sabr?fixture-secret"}
        });
        let mut sabr = base.clone();
        sabr["streamingData"]["formats"] = json!([{"itag":18,"mimeType":"video/mp4"}]);
        let sabr = parse_player(&http, &sabr, "AbcDEfghi_1").unwrap();
        assert_eq!(unavailable_rank(&sabr), 1);

        let mut root = base.clone();
        root["drmFamilies"] = json!(["fixture-secret"]);
        let mut data = base.clone();
        data["streamingData"]["licenseInfos"] = json!([{"label":"fixture-secret"}]);
        let mut skipped = base.clone();
        skipped["streamingData"]["formats"] = json!([
            {"itag":18,"mimeType":"video/mp4"},
            {"itag":19,"drmTrackType":"fixture-secret"}
        ]);
        let request: JobRequest =
            serde_json::from_value(json!({"url":"https://youtu.be/AbcDEfghi_1"})).unwrap();
        for (fixture, count) in [(root, 0), (data, 0), (skipped.clone(), 1)] {
            let parsed = parse_player(&http, &fixture, "AbcDEfghi_1").unwrap();
            assert_eq!(parsed.streams.len(), count);
            assert!(!usable(&parsed));
            assert_eq!(parsed.info.unavailable_reason.as_deref(), Some(PROTECTED_STREAM_REASON));
            assert!(unavailable_rank(&parsed) > unavailable_rank(&sabr));
            for error in [
                parsed.no_playable_youtube_error(),
                parsed.select(&request).err().unwrap(),
            ] {
                assert_eq!(error.code, Code::AccessRestricted);
                assert!(!error.retryable);
                assert!(error.unsupported_reason.is_none());
            }
            assert!(!serde_json::to_string(&parsed.info).unwrap().contains("fixture-secret"));
        }

        // A per-entry protection marker cannot invalidate an independently
        // offered ordinary URL or ordinary manifest.
        let mut direct = skipped.clone();
        direct["streamingData"]["formats"][0]["url"] =
            json!("https://example.googlevideo.com/authorized-fixture");
        let mut manifest = skipped;
        manifest["streamingData"]["hlsManifestUrl"] =
            json!("https://example.googlevideo.com/authorized-fixture.m3u8");
        for fixture in [direct, manifest] {
            let parsed = parse_player(&http, &fixture, "AbcDEfghi_1").unwrap();
            assert!(usable(&parsed));
            assert!(parsed.info.unavailable_reason.is_none());
        }

        let mut signature = base;
        signature["streamingData"]["formats"] = json!([
            {"itag":19,"signatureCipher":"url=https%3A%2F%2Fexample.googlevideo.com%2Fvideo&s=fixture-secret"}
        ]);
        let parsed = parse_player(&http, &signature, "AbcDEfghi_1").unwrap();
        assert!(parsed.streams.is_empty());
        assert_eq!(parsed.info.unavailable_reason.as_deref(), Some(SIGNATURE_REQUIRED_REASON));
        assert_eq!(parsed.no_playable_youtube_error().code, Code::SignatureRequired);
        assert!(unavailable_rank(&parsed) > unavailable_rank(&sabr));
    }

    #[test]
    fn nested_reload_reason_must_be_empty_or_exact() {
        for reason in [
            Value::Null,
            json!(""),
            json!({"runs":[]}),
            json!(RELOAD_REASON),
            json!({"simpleText":RELOAD_REASON}),
            json!({"runs":[{"text":"The page needs to be "},{"text":"reloaded."}]}),
        ] {
            assert!(nested_reason_compatible(&reason));
        }
        for reason in [
            json!("Account verification required"),
            json!({"simpleText":"fixture-conflict"}),
            json!({"runs":[{"text":"The page needs to be "},{"text":"verified."}]}),
            json!({"simpleText":RELOAD_REASON,"runs":[{"text":"fixture-conflict"}]}),
            json!({"runs":[{"text":RELOAD_REASON,"unknown":"fixture-conflict"}]}),
        ] {
            assert!(!nested_reason_compatible(&reason));
        }
    }

    #[tokio::test]
    async fn data_only_player_fixture() {
        let http = Http::new(Network::default()).unwrap();
        let data = json!({
            "playabilityStatus":{"status":"OK"},
            "videoDetails":{"videoId":"AbcDEfghi_1","title":"Synthetic fixture","lengthSeconds":"21"},
            "streamingData":{"formats":[
                {"itag":18,"mimeType":"video/mp4; codecs=\"avc1, mp4a\"","height":360,
                 "url":"https://example.googlevideo.com/videoplayback?sig=issued"},
                {"itag":19,"mimeType":"video/mp4","signatureCipher":"url=https%3A%2F%2Fexample.googlevideo.com%2Fvideo&s=undecoded"}
            ]},
            "captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
              {"baseUrl":"https://www.youtube.com/api/timedtext?v=AbcDEfghi_1","languageCode":"en"}
            ]}}
        });
        let result = parse_player(&http, &data, "AbcDEfghi_1").unwrap();
        assert_eq!(result.info.duration_seconds, Some(21));
        assert_eq!(result.info.captions[0].language, "en");
        assert!(result.streams[0].url.is_some());
        assert_eq!(
            result.info.formats[1].unavailable_reason.as_deref(),
            Some("signature_transformation_required")
        );
        assert!(result.streams[1].url.is_none());
        assert!(parse_player(&http, &data, "Different11").is_err());
    }
}
