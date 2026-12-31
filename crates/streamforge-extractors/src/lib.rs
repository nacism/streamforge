#![forbid(unsafe_code)]

mod quality_selection;
mod youtube;

use async_trait::async_trait;
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use std::sync::Arc;
use streamforge_core::{
    Code, Error, Result,
    error::{PROTECTED_STREAM_REASON, SABR_ONLY_REASON, SIGNATURE_REQUIRED_REASON},
    http::{Http, Scope, parse_url, youtube_input_host},
    model::{Format, JobRequest, MediaInfo, Output, Protocol, QualitySelection, known_ext},
};
use tokio_util::sync::CancellationToken;
use url::Url;

#[derive(Clone)]
pub struct Stream {
    pub format: Format,
    pub url: Option<Url>,
    pub scope: Scope,
}

#[derive(Clone)]
pub struct Asset {
    pub id: String,
    pub url: Url,
    pub scope: Scope,
}

pub struct Extracted {
    pub info: MediaInfo,
    pub streams: Vec<Stream>,
    pub captions: Vec<Asset>,
    pub thumbnails: Vec<Asset>,
}

impl Extracted {
    pub fn select_for_job(
        &self,
        request: &JobRequest,
        max_bytes: u64,
    ) -> Result<(Vec<Stream>, Option<QualitySelection>)> {
        if self.info.platform == "youtube"
            && request.format_ids.is_empty()
            && !request.audio_only
            && !request.output.audio()
        {
            return quality_selection::select(self, request, true, max_bytes);
        }
        Ok((self.select(request)?, None))
    }

    pub fn select(&self, request: &JobRequest) -> Result<Vec<Stream>> {
        if self.info.platform == "youtube" {
            return self.select_youtube(request, true);
        }
        let audio_only = request.audio_only || request.output.audio();
        if !request.format_ids.is_empty() {
            return request
                .format_ids
                .iter()
                .map(|id| {
                    let stream = self
                        .streams
                        .iter()
                        .find(|f| f.format.id == *id)
                        .ok_or_else(|| Error::invalid("Unknown format id"))?;
                    available(stream)?;
                    if audio_only && stream.format.has_audio == Some(false) {
                        return Err(Error::invalid("Selected format has no audio"));
                    }
                    Ok(stream.clone())
                })
                .collect();
        }
        let usable = || {
            self.streams
                .iter()
                .filter(|s| s.url.is_some() && s.format.available)
        };
        let best_audio = || {
            usable()
                .filter(|s| s.format.has_audio == Some(true) && s.format.has_video == Some(false))
                .max_by_key(|s| s.format.bitrate.unwrap_or_default())
        };
        let rank = |s: &&Stream| {
            (
                s.format.height.unwrap_or_default(),
                s.format.bitrate.unwrap_or_default(),
            )
        };
        let progressive = || {
            usable()
                .filter(|s| s.format.has_video == Some(true) && s.format.has_audio == Some(true))
                .max_by_key(rank)
        };
        if audio_only {
            if let Some(s) = best_audio()
                .or_else(progressive)
                .or_else(|| usable().find(|s| s.format.has_audio != Some(false)))
            {
                return Ok(vec![s.clone()]);
            }
        } else {
            // Prefer a complete file automatically; request two format IDs for explicit adaptive mux.
            if let Some(s) = progressive() {
                return Ok(vec![s.clone()]);
            }
            if let Some(video) = usable()
                .filter(|s| s.format.has_video == Some(true))
                .max_by_key(rank)
            {
                let mut selected = vec![video.clone()];
                if video.format.has_audio == Some(false)
                    && let Some(audio) = best_audio()
                {
                    selected.push(audio.clone());
                }
                return Ok(selected);
            }
            if let Some(s) = usable().next() {
                return Ok(vec![s.clone()]);
            }
        }
        if self.streams.iter().any(|s| {
            s.format.unavailable_reason.as_deref() == Some("signature_transformation_required")
        }) {
            return Err(Error::new(
                Code::SignatureRequired,
                "No usable stream: the platform did not supply a directly usable signature",
            ));
        }
        Err(Error::unsupported(
            "No downloadable format matches this request",
        ))
    }

    /// Resolve only the saved representations after a retry/restart or one link refresh.
    /// No signed URLs are stored with the selection.
    pub fn reselect(&self, pinned: &[Format]) -> Result<Vec<Stream>> {
        self.reselect_mode(pinned, true)
    }

    fn reselect_mode(&self, pinned: &[Format], require_url: bool) -> Result<Vec<Stream>> {
        if self.info.platform != "youtube" || !(1..=2).contains(&pinned.len()) {
            return Err(Error::new(
                Code::ResourceChanged,
                "YouTube selection is no longer available",
            ));
        }
        if let Some(error) = self.global_protection_error() {
            return Err(error);
        }
        pinned
            .iter()
            .map(|old| {
                let new = self
                    .streams
                    .iter()
                    .find(|s| s.format.id == old.id)
                    .ok_or_else(|| {
                        if self.info.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON) {
                            Error::unsupported_sabr()
                        } else {
                            Error::new(
                                Code::ResourceChanged,
                                "A previously selected YouTube format is no longer offered",
                            )
                        }
                    })?;
                available_mode(new, require_url)?;
                let format = &new.format;
                if old.protocol != format.protocol
                    || old.container != format.container
                    || old.mime_type != format.mime_type
                    || old.codecs != format.codecs
                    || old.width != format.width
                    || old.height != format.height
                    || old.fps != format.fps
                    || old.has_audio != format.has_audio
                    || old.has_video != format.has_video
                    || (!require_url && old.bytes.is_some() && old.bytes != format.bytes)
                {
                    return Err(Error::new(
                        Code::ResourceChanged,
                        "A previously selected YouTube representation changed",
                    ));
                }
                Ok(new.clone())
            })
            .collect()
    }

    fn select_youtube(&self, request: &JobRequest, require_url: bool) -> Result<Vec<Stream>> {
        if let Some(error) = self.global_protection_error() {
            return Err(error);
        }
        if self.streams.is_empty()
            && self.info.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON)
        {
            return Err(Error::unsupported_sabr());
        }
        let audio_only = request.audio_only || request.output.audio();
        let compatible =
            |s: &Stream| request.transcode || copies_to(&s.format, request.output, audio_only);
        let is_audio =
            |s: &Stream| s.format.has_audio == Some(true) && s.format.has_video == Some(false);
        let is_video =
            |s: &Stream| s.format.has_video == Some(true) && s.format.has_audio == Some(false);
        if !request.format_ids.is_empty() {
            let mut selected = Vec::new();
            for id in &request.format_ids {
                let stream = self
                    .streams
                    .iter()
                    .find(|s| s.format.id == *id)
                    .ok_or_else(|| Error::invalid("Unknown YouTube format id"))?;
                available_mode(stream, require_url)?;
                if audio_only && stream.format.has_audio == Some(false) {
                    return Err(Error::invalid("Selected YouTube format has no audio"));
                }
                if !compatible(stream) {
                    return Err(copy_error());
                }
                selected.push(stream.clone());
            }
            if let [a, b] = selected.as_slice()
                && (a.format.protocol != Protocol::Http
                    || b.format.protocol != Protocol::Http
                    || !((is_audio(a) && is_video(b)) || (is_video(a) && is_audio(b))))
            {
                return Err(Error::invalid(
                    "Two YouTube formats must be one audio-only and one video-only HTTP stream",
                ));
            }
            return Ok(selected);
        }
        let candidates = || {
            self.streams
                .iter()
                .filter(|s| s.format.available && (!require_url || s.url.is_some()))
        };
        let usable = || candidates().filter(|s| compatible(s));
        let best_audio = || {
            usable().filter(|s| is_audio(s)).max_by(|a, b| {
                (a.format.bitrate, &a.format.id).cmp(&(b.format.bitrate, &b.format.id))
            })
        };
        let progressive = || {
            usable()
                .filter(|s| s.format.has_audio == Some(true) && s.format.has_video == Some(true))
                .max_by(video_rank)
        };
        let manifest = || {
            usable()
                .filter(|s| s.format.protocol != Protocol::Http)
                .min_by(|a, b| a.format.id.cmp(&b.format.id))
        };
        if audio_only {
            if let Some(stream) = best_audio()
                .or_else(progressive)
                .or_else(manifest)
                .or_else(|| usable().find(|s| s.format.has_audio.is_none()))
            {
                return Ok(vec![stream.clone()]);
            }
        } else {
            if let Some(stream) = progressive() {
                return Ok(vec![stream.clone()]);
            }
            let video = || usable().filter(|s| is_video(s)).max_by(video_rank);
            if let (Some(video), Some(audio)) = (video(), best_audio()) {
                return Ok(vec![video.clone(), audio.clone()]);
            }
            if let Some(stream) = manifest() {
                return Ok(vec![stream.clone()]);
            }
            let promised_audio = self
                .streams
                .iter()
                .any(|s| s.format.has_audio == Some(true));
            if !promised_audio
                && let Some(stream) = usable()
                    .filter(|s| s.format.has_video == Some(true))
                    .max_by(video_rank)
            {
                return Ok(vec![stream.clone()]);
            }
        }
        if candidates().any(|s| !compatible(s)) {
            return Err(copy_error());
        }
        Err(self.no_playable_youtube_error())
    }

    // Overall protection is derived from the original response only when
    // no supported stream is usable; it must not be hidden by skipped formats.
    fn global_protection_error(&self) -> Option<Error> {
        match self.info.unavailable_reason.as_deref() {
            Some(PROTECTED_STREAM_REASON) => Some(Error::new(
                Code::AccessRestricted,
                "YouTube reported protected streams and provided no playable format",
            )),
            Some(SIGNATURE_REQUIRED_REASON) => Some(Error::new(
                Code::SignatureRequired,
                "YouTube did not supply a directly usable signature",
            )),
            _ => None,
        }
    }

    /// The doctor and automatic selection share the same terminal diagnosis.
    pub fn no_playable_youtube_error(&self) -> Error {
        if let Some(error) = self.global_protection_error() {
            return error;
        }
        if let Some(stream) = self.streams.iter().find(|s| {
            matches!(
                s.format.unavailable_reason.as_deref(),
                Some("signature_transformation_required" | "protected_stream")
            )
        }) && let Err(error) = available(stream)
        {
            return error;
        }
        if self.info.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON)
            || self.streams.iter().any(|s| {
                s.format.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON)
            })
        {
            return Error::unsupported_sabr();
        }
        Error::unsupported(
            "YouTube did not supply the needed playable tracks; choose an available authorized format",
        )
    }
}

// External metadata uses only sanitized format descriptors, never media URLs.
// This separate entry point returns formats, not native downloader streams.
pub fn select_external_youtube(
    info: &MediaInfo,
    request: &JobRequest,
    pinned: &[Format],
    max_bytes: u64,
) -> Result<(Vec<Format>, Option<QualitySelection>)> {
    if info.platform != "youtube" {
        return Err(Error::internal());
    }
    let extracted = Extracted {
        info: info.clone(),
        streams: info.formats.iter().cloned().map(|format| Stream {
            format, url: None, scope: Scope::YoutubeMedia,
        }).collect(),
        captions: vec![],
        thumbnails: vec![],
    };
    let (selected, quality) = if !pinned.is_empty() {
        (extracted.reselect_mode(pinned, false)?, None)
    } else if !request.format_ids.is_empty() || request.audio_only || request.output.audio() {
        (extracted.select_youtube(request, false)?, None)
    } else {
        quality_selection::select(&extracted, request, false, max_bytes)?
    };
    Ok((selected.into_iter().map(|stream| stream.format).collect(), quality))
}

pub fn youtube_video_id(input: &str) -> Result<String> {
    youtube::video_id(&parse_url(input)?).map_err(|e| e.at(streamforge_core::Stage::SourceValidation))
}

fn available(stream: &Stream) -> Result<()> {
    available_mode(stream, true)
}

fn available_mode(stream: &Stream, require_url: bool) -> Result<()> {
    if stream.format.available && (!require_url || stream.url.is_some()) {
        return Ok(());
    }
    if stream.format.unavailable_reason.as_deref() == Some("signature_transformation_required") {
        return Err(Error::new(
            Code::SignatureRequired,
            "Selected format requires a transformed signature",
        ));
    }
    if stream.format.unavailable_reason.as_deref() == Some("protected_stream") {
        return Err(Error::new(
            Code::AccessRestricted,
            "Selected YouTube format is protected",
        ));
    }
    if stream.format.unavailable_reason.as_deref() == Some(SABR_ONLY_REASON) {
        return Err(Error::unsupported_sabr());
    }
    Err(Error::unsupported("Selected format is not downloadable"))
}

fn video_rank(a: &&Stream, b: &&Stream) -> std::cmp::Ordering {
    (
        a.format.height,
        a.format.fps,
        a.format.bitrate,
        &a.format.id,
    )
        .cmp(&(
            b.format.height,
            b.format.fps,
            b.format.bitrate,
            &b.format.id,
        ))
}

fn copy_error() -> Error {
    Error::unsupported(
        "The selected codecs do not fit the requested container; choose compatible formats, MKV, or explicit transcoding",
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodecKind {
    Audio,
    Video,
    Unknown,
}

fn codec_prefix(codec: &str) -> &str {
    codec.split('.').next().unwrap_or(codec)
}

fn codec_kind(codec: &str) -> CodecKind {
    match codec_prefix(codec) {
        "mp4a" | "aac" | "opus" | "vorbis" | "mp3" | "ac-3" | "ec-3" | "alac" | "flac" => {
            CodecKind::Audio
        }
        "avc1" | "avc3" | "h264" | "hvc1" | "hev1" | "hevc" | "av01" | "av1" | "vp8" | "vp08"
        | "vp9" | "vp09" => CodecKind::Video,
        _ => CodecKind::Unknown,
    }
}

fn copies_to(format: &Format, output: Output, audio_only: bool) -> bool {
    // Preserve explicit manifest selection and audio-only behavior.
    format.protocol != Protocol::Http || codecs_copy_to(format, output, audio_only)
}

fn codecs_copy_to(format: &Format, output: Output, audio_only: bool) -> bool {
    if matches!(output, Output::Original | Output::Mkv) {
        return true;
    }
    // Reject known mismatches. Undisclosed manifest codecs and unknown tags
    // are still decided by FFmpeg and the final probe.
    format.codecs.iter().all(|c| {
        let name = codec_prefix(c);
        match (output, codec_kind(c)) {
            (_, CodecKind::Unknown) => true,
            (_, CodecKind::Video) if audio_only => true,
            (Output::Mp4, CodecKind::Video) => matches!(
                name,
                "avc1"
                    | "avc3"
                    | "h264"
                    | "hvc1"
                    | "hev1"
                    | "hevc"
                    | "av01"
                    | "av1"
                    | "vp9"
                    | "vp09"
            ),
            (Output::Mp4 | Output::M4a, CodecKind::Audio) => matches!(
                name,
                "mp4a" | "aac" | "mp3" | "ac-3" | "ec-3" | "alac" | "opus"
            ),
            (Output::Webm, CodecKind::Video) => {
                matches!(name, "vp8" | "vp08" | "vp9" | "vp09" | "av01" | "av1")
            }
            (Output::Webm, CodecKind::Audio) => matches!(name, "opus" | "vorbis"),
            (Output::Mp3, CodecKind::Audio) => name == "mp3",
            _ => false,
        }
    })
}

#[async_trait]
pub trait Extractor: Send + Sync {
    fn matches(&self, url: &Url) -> bool;
    fn validate(&self, http: &Http, url: &Url) -> Result<()>;
    async fn extract(
        &self,
        http: &Http,
        url: Url,
        limit: usize,
        token: &CancellationToken,
    ) -> Result<Extracted>;
}

#[derive(Clone)]
pub struct Registry {
    http: Http,
    limit: usize,
    extractors: Arc<[Arc<dyn Extractor>]>,
}

impl Registry {
    pub fn new(http: Http, limit: usize) -> Self {
        Self::with_extractors(
            http,
            limit,
            vec![Arc::new(youtube::Youtube), Arc::new(Direct)],
        )
    }

    pub fn with_extractors(http: Http, limit: usize, extractors: Vec<Arc<dyn Extractor>>) -> Self {
        Self {
            http,
            limit,
            extractors: extractors.into(),
        }
    }

    fn extractor(&self, url: &Url) -> Result<&dyn Extractor> {
        self.extractors
            .iter()
            .find(|e| e.matches(url))
            .map(AsRef::as_ref)
            .ok_or_else(|| Error::unsupported("No extractor supports this URL"))
    }

    pub fn validate_source(&self, input: &str) -> Result<()> {
        let url = parse_url(input)?;
        self.extractor(&url)?.validate(&self.http, &url)
    }

    pub async fn extract(&self, input: &str, token: &CancellationToken) -> Result<Extracted> {
        let url = parse_url(input)?;
        let extractor = self.extractor(&url)?;
        extractor.validate(&self.http, &url)?;
        extractor.extract(&self.http, url, self.limit, token).await
    }
}

struct Direct;

#[async_trait]
impl Extractor for Direct {
    fn matches(&self, url: &Url) -> bool {
        !youtube_input_host(url)
    }
    fn validate(&self, http: &Http, url: &Url) -> Result<()> {
        http.validate_url(url, Scope::Source)
    }

    async fn extract(
        &self,
        http: &Http,
        url: Url,
        _: usize,
        token: &CancellationToken,
    ) -> Result<Extracted> {
        let response = http
            .get(url.clone(), Scope::Source, HeaderMap::new(), token)
            .await?;
        Http::require_status(&response, Scope::Source)?;
        let location = response.url().clone();
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<mime::Mime>().ok());
        let path = location.path().to_ascii_lowercase();
        let protocol = match mime.as_ref().map(mime::Mime::essence_str) {
            Some(
                "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/mpegurl"
                | "audio/x-mpegurl",
            ) => Protocol::Hls,
            Some("application/dash+xml") => Protocol::Dash,
            _ if path.ends_with(".m3u8") => Protocol::Hls,
            _ if path.ends_with(".mpd") => Protocol::Dash,
            _ => Protocol::Http,
        };
        if protocol == Protocol::Http
            && mime.as_ref().is_some_and(|m| {
                m.type_() == mime::TEXT || m.essence_str() == "application/xhtml+xml"
            })
        {
            return Err(Error::unsupported("Direct URL did not return media"));
        }
        let id = match protocol {
            Protocol::Http => "direct",
            Protocol::Hls => "hls",
            Protocol::Dash => "dash",
        };
        let mut format = Format::new(id, protocol);
        if protocol == Protocol::Http {
            format.bytes = response.content_length();
            format.container = mime
                .as_ref()
                .and_then(|m| container_from_mime(m, Some(&path)))
                .or_else(|| path.rsplit_once('.').and_then(|(_, ext)| known_ext(ext)))
                .map(str::to_owned);
            if let Some(m) = mime.as_ref() {
                if m.type_() == mime::AUDIO {
                    format.has_audio = Some(true);
                    format.has_video = Some(false);
                } else if m.type_() == mime::VIDEO {
                    format.has_video = Some(true);
                }
            }
        }
        format.mime_type = mime.as_ref().map(|m| m.essence_str().to_owned());
        let title = url
            .path_segments()
            .and_then(|mut items| items.next_back())
            .filter(|s| !s.is_empty())
            .unwrap_or("Direct media")
            .chars()
            .take(200)
            .collect();
        Ok(Extracted {
            info: MediaInfo {
                platform: "http".into(),
                id: None,
                title,
                author: None,
                description: None,
                duration_seconds: None,
                formats: vec![format.clone()],
                unavailable_reason: None,
                captions: vec![],
                thumbnails: vec![],
            },
            streams: vec![Stream {
                format,
                url: Some(location),
                scope: Scope::Source,
            }],
            captions: vec![],
            thumbnails: vec![],
        })
    }
}

fn container_from_mime(value: &mime::Mime, path: Option<&str>) -> Option<&'static str> {
    match value.essence_str() {
        "audio/mp4" => Some("m4a"),
        "audio/mpeg" if path.is_some_and(|p| p.ends_with(".mp2")) => Some("mp2"),
        "audio/mpeg" => Some("mp3"),
        "audio/x-matroska" => Some("mka"),
        "video/mpeg" => Some("mpeg"),
        _ => known_ext(value.subtype().as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mpeg_video_and_audio_have_distinct_containers() {
        assert_eq!(
            container_from_mime(&"video/mpeg".parse().unwrap(), None),
            Some("mpeg")
        );
        assert_eq!(
            container_from_mime(&"audio/mpeg".parse().unwrap(), None),
            Some("mp3")
        );
        assert_eq!(known_ext("mpeg"), Some("mpeg"));
    }
    fn youtube(streams: Vec<Stream>) -> Extracted {
        Extracted {
            info: MediaInfo {
                platform: "youtube".into(),
                id: Some("Fixture1234".into()),
                title: "Synthetic fixture".into(),
                author: None,
                description: None,
                duration_seconds: Some(3),
                formats: vec![],
                unavailable_reason: None,
                captions: vec![],
                thumbnails: vec![],
            },
            streams,
            captions: vec![],
            thumbnails: vec![],
        }
    }

    fn stream(id: &str, codecs: &[&str], audio: bool, video: bool) -> Stream {
        let mut format = Format::new(id, Protocol::Http);
        format.height = video.then_some(360);
        format.has_audio = Some(audio);
        format.has_video = Some(video);
        format.codecs = codecs.iter().map(|s| (*s).into()).collect();
        Stream {
            format,
            scope: Scope::YoutubeMedia,
            url: Some(parse_url("https://example.googlevideo.com/synthetic").unwrap()),
        }
    }

    #[test]
    fn native_job_selection_prefers_supported_higher_tracks_and_uses_manifest_fallback() {
        let request: JobRequest = serde_json::from_value(serde_json::json!({
            "url":"https://youtu.be/Fixture1234", "output":"mp4"
        }))
        .unwrap();
        let mut low = stream("18", &["avc1", "mp4a"], true, true);
        low.format.bytes = Some(3_000_000);
        let mut high = stream("137", &["avc1"], false, true);
        high.format.height = Some(1080);
        high.format.bytes = Some(35_000_000);
        let mut audio = stream("140", &["mp4a"], true, false);
        audio.format.bytes = Some(1_000_000);
        let mut manifest = stream("hls", &[], false, false);
        manifest.format.has_audio = None;
        manifest.format.has_video = None;
        manifest.format.protocol = Protocol::Hls;
        let data = youtube(vec![low, high, audio, manifest.clone()]);
        let (formats, reason) = data.select_for_job(&request, 49_000_000).unwrap();
        let ids = formats.iter().map(|s| s.format.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["137", "140"]);
        assert!(reason.is_none());
        let (formats, reason) = data.select_for_job(&request, 10_000_000).unwrap();
        assert_eq!(formats[0].format.id, "18");
        assert_eq!(reason.unwrap().highest_compatible_resolution, 1080);
        let (formats, _) = youtube(vec![manifest]).select_for_job(&request, 10_000_000).unwrap();
        assert_eq!(formats[0].format.protocol, Protocol::Hls);
    }

    #[test]
    fn youtube_does_not_choose_incompatible_container_or_silent_fallback() {
        let mut request: JobRequest = serde_json::from_value(serde_json::json!({
            "url":"https://youtu.be/Fixture1234", "output":"mp4"
        }))
        .unwrap();
        let data = youtube(vec![
            stream("18", &["vp8", "opus"], true, true),
            stream("137", &["avc1.42001E"], false, true),
            stream("140", &["mp4a.40.2"], true, false),
        ]);
        let formats = data.select(&request).unwrap();
        assert_eq!(
            formats
                .iter()
                .map(|s| s.format.id.as_str())
                .collect::<Vec<_>>(),
            ["137", "140"]
        );
        request.format_ids = vec!["18".into()];
        assert_eq!(data.select(&request).err().unwrap().code, Code::Unsupported);
        request.transcode = true;
        assert_eq!(data.select(&request).unwrap()[0].format.id, "18");
        request.transcode = false;
        request.format_ids = vec!["18".into(), "140".into()];
        request.output = Output::Original;
        assert_eq!(
            data.select(&request).err().unwrap().code,
            Code::InvalidInput
        );
        request.format_ids.clear();
        let mut unavailable_audio = stream("140", &["mp4a.40.2"], true, false);
        unavailable_audio.url = None;
        unavailable_audio.format.available = false;
        unavailable_audio.format.unavailable_reason =
            Some("signature_transformation_required".into());
        let silence = youtube(vec![
            stream("137", &["avc1"], false, true),
            unavailable_audio,
        ]);
        assert_eq!(
            silence.select(&request).err().unwrap().code,
            Code::SignatureRequired
        );
        request.format_ids.push("137".into());
        assert_eq!(
            silence.select(&request).unwrap()[0].format.has_audio,
            Some(false)
        );
    }
}
