use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{Error, Result, http::parse_url};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Http,
    Hls,
    Dash,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Format {
    pub id: String,
    pub protocol: Protocol,
    pub container: Option<String>,
    pub mime_type: Option<String>,
    pub codecs: Vec<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub bitrate: Option<u64>,
    pub bytes: Option<u64>,
    pub has_audio: Option<bool>,
    pub has_video: Option<bool>,
    pub available: bool,
    pub unavailable_reason: Option<String>,
}

impl Format {
    /// Orientation-neutral displayed quality without changing the actual geometry.
    pub fn video_resolution(&self) -> Option<u32> {
        let height = self.height.filter(|h| *h > 0)?;
        Some(self.width.filter(|w| *w > 0).map_or(height, |width| width.min(height)))
    }

    pub fn new(id: impl Into<String>, protocol: Protocol) -> Self {
        Self {
            id: id.into(),
            protocol,
            container: None,
            mime_type: None,
            codecs: Vec::new(),
            width: None,
            height: None,
            fps: None,
            bitrate: None,
            bytes: None,
            has_audio: None,
            has_video: None,
            available: true,
            unavailable_reason: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Caption {
    pub id: String,
    pub language: String,
    pub label: String,
    pub automatic: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Thumbnail {
    pub id: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MediaInfo {
    pub platform: String,
    pub id: Option<String>,
    pub title: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub duration_seconds: Option<u64>,
    pub formats: Vec<Format>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub captions: Vec<Caption>,
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    #[default]
    Original,
    Mp4,
    Mkv,
    Webm,
    M4a,
    Mp3,
}

impl Output {
    pub fn ext(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::Mp4 => Some("mp4"),
            Self::Mkv => Some("mkv"),
            Self::Webm => Some("webm"),
            Self::M4a => Some("m4a"),
            Self::Mp3 => Some("mp3"),
        }
    }
    pub fn audio(self) -> bool {
        matches!(self, Self::M4a | Self::Mp3)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct JobRequest {
    pub url: String,
    #[serde(default)]
    pub format_ids: Vec<String>,
    #[serde(default)]
    pub output: Output,
    /// Optional per-job ceiling on the media inputs and final output in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<u64>,
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    pub transcode: bool,
    #[serde(default)]
    pub caption_ids: Vec<String>,
    #[serde(default)]
    pub include_thumbnail: bool,
    #[serde(default)]
    pub priority: i8,
}

impl JobRequest {
    pub fn media_limit(&self, configured: u64) -> u64 {
        self.max_output_bytes.map_or(configured, |limit| configured.min(limit))
    }

    pub fn validate(&self) -> Result<()> {
        parse_url(&self.url)?;
        if self.max_output_bytes.is_some_and(|n| !(1_024..=1024_u64.pow(4)).contains(&n)) {
            return Err(Error::invalid("max_output_bytes must be between 1024 bytes and 1 TiB"));
        }
        if self.format_ids.len() > 2 || self.caption_ids.len() > 8 {
            return Err(Error::invalid(
                "Select up to two formats and eight captions",
            ));
        }
        for ids in [&self.format_ids, &self.caption_ids] {
            for (i, id) in ids.iter().enumerate() {
                if id.is_empty()
                    || id.len() > 80
                    || ids[..i].contains(id)
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(Error::invalid("Invalid or duplicate format/caption id"));
                }
            }
        }
        if !(-10..=10).contains(&self.priority) {
            return Err(Error::invalid("Priority must be between -10 and 10"));
        }
        if self.transcode && self.output == Output::Original {
            return Err(Error::invalid(
                "Explicit output is required for transcoding",
            ));
        }
        if (self.audio_only || self.output.audio()) && self.format_ids.len() > 1 {
            return Err(Error::invalid(
                "Select at most one format for audio-only output",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
    pub fn terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

impl std::str::FromStr for State {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            _ => Err(Error::internal()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Progress {
    pub phase: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub processing_percent: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VerifiedMedia {
    pub demuxer: String,
    pub duration_seconds: Option<f64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub has_video: bool,
    pub has_audio: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Artifact {
    pub id: String,
    pub name: String,
    pub content_type: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<VerifiedMedia>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualitySelectionReason {
    SizeLimit,
    UnknownSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct QualitySelection {
    pub selected_resolution: u32,
    pub highest_compatible_resolution: u32,
    pub max_output_bytes: u64,
    pub reason: QualitySelectionReason,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Job {
    pub id: Uuid,
    pub state: State,
    pub priority: i8,
    pub attempts: u32,
    pub cancel_requested: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub expires_at_ms: Option<i64>,
    pub progress: Progress,
    pub error: Option<Error>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_formats: Vec<Format>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_selection: Option<QualitySelection>,
    pub artifacts: Vec<Artifact>,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub fn media_content_type(ext: &str) -> &'static str {
    match ext {
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mka" => "audio/x-matroska",
        "mpeg" => "video/mpeg",
        "m4a" => "audio/mp4",
        "mp3" | "mp2" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "ts" => "video/mp2t",
        "vtt" => "text/vtt",
        "xml" => "application/xml",
        "json" => "application/json",
        "jpg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

pub fn known_ext(hint: &str) -> Option<&'static str> {
    match hint.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => Some("mp4"),
        "webm" => Some("webm"),
        "mkv" | "matroska" => Some("mkv"),
        "m4a" => Some("m4a"),
        "mp3" => Some("mp3"),
        "mp2" => Some("mp2"),
        "mpeg" | "mpg" => Some("mpeg"),
        "mka" => Some("mka"),
        "ogg" | "opus" => Some("ogg"),
        "wav" | "x-wav" => Some("wav"),
        "flac" => Some("flac"),
        "aac" => Some("aac"),
        "ts" | "mp2t" => Some("ts"),
        "vtt" => Some("vtt"),
        "xml" => Some("xml"),
        "json" => Some("json"),
        "jpg" | "jpeg" => Some("jpg"),
        "png" => Some("png"),
        "webp" => Some("webp"),
        _ => None,
    }
}
