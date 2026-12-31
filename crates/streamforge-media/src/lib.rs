#![forbid(unsafe_code)]

use serde_json::Value;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use streamforge_core::{
    Code, Error, Result,
    config::Media,
    fs::{remove_file, safe_file},
    model::{Format, Output, VerifiedMedia},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const DEMUXERS: &str = "mov,matroska,webm,mpegts,mpeg,mp3,ogg,wav,flac,aac";
const MAX_CAPTURE: usize = 256 * 1024;

#[derive(Clone)]
pub struct Processor {
    config: Media,
}

#[derive(Default)]
pub struct ProcessingProgress(AtomicU32);
impl ProcessingProgress {
    pub fn percent(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
    pub fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
    fn update(&self, n: u32) {
        self.0.fetch_max(n.min(99), Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct Probe {
    audio: Option<u32>,
    video: Option<u32>,
    duration: Option<f64>,
    demuxer: String,
    audio_codec: Option<String>,
    video_codec: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

pub struct Verify<'a> {
    pub extension: &'a str,
    pub expect_audio: Option<bool>,
    pub expect_video: Option<bool>,
    pub duration_seconds: Option<u64>,
}

pub struct Convert<'a> {
    pub inputs: &'a [PathBuf],
    pub output: &'a Path,
    pub format: Output,
    pub audio_only: bool,
    pub transcode: bool,
    pub max_bytes: u64,
}

fn expected_codec(tag: &str) -> Option<(bool, &'static str)> {
    match tag.split('.').next()? {
        "avc1" | "avc3" | "h264" => Some((true, "h264")),
        "hvc1" | "hev1" | "hevc" => Some((true, "hevc")),
        "vp8" | "vp08" => Some((true, "vp8")),
        "vp9" | "vp09" => Some((true, "vp9")),
        "av01" | "av1" => Some((true, "av1")),
        "mp4a" | "aac" => Some((false, "aac")),
        "opus" => Some((false, "opus")),
        "vorbis" => Some((false, "vorbis")),
        "mp3" => Some((false, "mp3")),
        "flac" => Some((false, "flac")),
        _ => None,
    }
}

fn media_error(message: &'static str) -> Error {
    Error::new(Code::MediaProcessing, message)
}

impl Processor {
    pub fn new(config: Media) -> Self {
        Self { config }
    }

    pub async fn check(&self, token: &CancellationToken) -> Result<()> {
        for program in [&self.config.ffmpeg, &self.config.ffprobe] {
            let mut command = command(program);
            command.arg("-version");
            run(command, token, Duration::from_secs(8), None).await?;
        }
        Ok(())
    }

    pub async fn convert(
        &self,
        job: Convert<'_>,
        progress: &ProcessingProgress,
        token: &CancellationToken,
    ) -> Result<u64> {
        if job.inputs.is_empty() || job.inputs.len() > 2 || job.format.ext().is_none() {
            return Err(Error::invalid("Invalid media conversion options"));
        }
        let mut probes = Vec::new();
        for path in job.inputs {
            probes.push(self.probe(path, token).await?);
        }
        let video = if job.audio_only || job.format.audio() {
            None
        } else {
            probes
                .iter()
                .enumerate()
                .find_map(|(i, p)| p.video.map(|index| (i, index)))
        };
        // If a second input was selected, prefer its audio track.
        let audio = probes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, p)| p.audio.map(|index| (i, index)));
        if (job.audio_only || job.format.audio()) && audio.is_none() {
            return Err(media_error("Selected media has no audio stream"));
        }
        if video.is_none() && audio.is_none() {
            return Err(media_error("No usable audio or video streams"));
        }
        if job.inputs.len() == 2
            && !matches!((video, audio), (Some((v, _)), Some((a, _))) if v != a)
        {
            return Err(media_error(
                "Two inputs must contribute separate audio and video tracks",
            ));
        }

        let duration = [video, audio]
            .into_iter()
            .flatten()
            .filter_map(|(i, _)| probes[i].duration)
            .reduce(f64::max);
        remove_file(job.output).await?;
        progress.reset();
        let mut ffmpeg = command(&self.config.ffmpeg);
        ffmpeg.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-n",
            "-max_alloc",
            "67108864",
            "-filter_threads",
            "1",
            "-filter_complex_threads",
            "1",
            "-progress",
            "pipe:1",
            "-nostats",
        ]);
        for source in job.inputs {
            ffmpeg
                .args([
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    DEMUXERS,
                    "-probesize",
                    "8000000",
                    "-analyzeduration",
                    "8000000",
                    "-threads",
                    "2",
                    "-i",
                ])
                .arg(source);
        }
        for (i, index) in [video, audio].into_iter().flatten() {
            ffmpeg.arg("-map").arg(format!("{i}:{index}"));
        }
        ffmpeg.args([
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-sn",
            "-dn",
            "-threads",
            "2",
        ]);
        if job.transcode {
            if video.is_some() {
                match job.format {
                    Output::Webm => {
                        ffmpeg.args([
                            "-c:v",
                            "libvpx-vp9",
                            "-deadline",
                            "good",
                            "-cpu-used",
                            "4",
                            "-row-mt",
                            "1",
                        ]);
                    }
                    _ => {
                        ffmpeg.args([
                            "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt",
                            "yuv420p",
                        ]);
                    }
                }
            }
            if audio.is_some() {
                let codec = match job.format {
                    Output::Webm => "libopus",
                    Output::Mp3 => "libmp3lame",
                    _ => "aac",
                };
                ffmpeg.args(["-c:a", codec, "-b:a", "160k"]);
            }
        } else {
            ffmpeg.args(["-c", "copy"]);
        }
        if matches!(job.format, Output::Mp4 | Output::M4a) {
            ffmpeg.args(["-movflags", "+faststart"]);
        }
        // Output options come from a closed enum, never from user-supplied flags.
        ffmpeg.arg("-f").arg(match job.format {
            Output::Mp4 | Output::M4a => "mp4",
            Output::Mkv => "matroska",
            Output::Webm => "webm",
            Output::Mp3 => "mp3",
            Output::Original => return Err(Error::internal()),
        });
        ffmpeg
            .arg("-fs")
            .arg(job.max_bytes.saturating_add(1).to_string())
            .arg(job.output);
        let runtime = Duration::from_secs(self.config.timeout_seconds);
        let outcome = run(ffmpeg, token, runtime, duration.map(|d| (progress, d))).await;
        if let Err(e) = outcome {
            remove_file(job.output).await?;
            return Err(e);
        }

        let bytes = safe_file(job.output)
            .await?
            .filter(|m| m.len() > 0)
            .ok_or_else(|| media_error("FFmpeg did not produce an output file"))?
            .len();
        if bytes > job.max_bytes {
            remove_file(job.output).await?;
            return Err(Error::limit(
                "The converted file exceeds the configured size limit",
            ));
        }
        let verified = self.probe(job.output, token).await?;
        if video.is_some() != verified.video.is_some()
            || audio.is_some() != verified.audio.is_some()
        {
            remove_file(job.output).await?;
            return Err(media_error(
                "Output streams did not match the requested conversion",
            ));
        }
        if let (Some(expected), Some(actual)) = (duration, verified.duration)
            && actual + (expected * 0.02).clamp(0.25, 4.0) < expected
        {
            remove_file(job.output).await?;
            return Err(media_error("Output duration is shorter than expected"));
        }
        Ok(bytes)
    }

    pub async fn verify(
        &self,
        path: &Path,
        expected: Verify<'_>,
        token: &CancellationToken,
    ) -> Result<VerifiedMedia> {
        let probe = self.probe(path, token).await?;
        Self::verify_probe(probe, expected)
    }

    /// Verify the actual external track before any conversion or publishing.
    pub async fn verify_selected(
        &self, path: &Path, extension: &str, format: &Format, duration: Option<u64>,
        token: &CancellationToken,
    ) -> Result<VerifiedMedia> {
        let probe = self.probe(path, token).await?;
        if format.has_video == Some(true)
            && (format.width.is_some_and(|w| probe.width != Some(w))
                || format.height.is_some_and(|h| probe.height != Some(h))) {
            return Err(media_error("External track dimensions differ from the selected representation"));
        }
        for codec in &format.codecs {
            if let Some((video, family)) = expected_codec(codec) {
                let actual = if video { probe.video_codec.as_deref() } else { probe.audio_codec.as_deref() };
                if actual != Some(family) {
                    return Err(media_error("External track codec differs from the selected representation"));
                }
            }
        }
        Self::verify_probe(probe, Verify {
            extension, expect_audio: format.has_audio, expect_video: format.has_video,
            duration_seconds: duration,
        })
    }

    fn verify_probe(probe: Probe, expected: Verify<'_>) -> Result<VerifiedMedia> {
        let has_video = probe.video.is_some();
        let has_audio = probe.audio.is_some();
        if (!has_video && !has_audio)
            || expected.expect_video.is_some_and(|want| want != has_video)
            || expected.expect_audio.is_some_and(|want| want != has_audio)
        {
            return Err(media_error(
                "Result contains different audio/video tracks than the selected YouTube formats",
            ));
        }
        let container = match expected.extension {
            "mp4" | "m4a" => Some("mov"),
            "mkv" | "mka" | "webm" => Some("matroska"),
            "ts" => Some("mpegts"),
            "mp2" | "mp3" => Some("mp3"),
            "mpeg" => Some("mpeg"),
            "ogg" => Some("ogg"),
            "wav" => Some("wav"),
            "flac" => Some("flac"),
            "aac" => Some("aac"),
            _ => None,
        };
        // ffprobe reports a demuxer family (e.g. matroska,webm), not an exact brand.
        if probe.demuxer.is_empty()
            || container.is_some_and(|name| !probe.demuxer.split(',').any(|entry| entry == name))
        {
            return Err(media_error(
                "Result container did not match the selected YouTube format",
            ));
        }
        let actual = probe
            .duration
            .ok_or_else(|| media_error("Result had no measurable playback duration"))?;
        if expected.duration_seconds.is_some_and(|seconds| {
            let wanted = seconds as f64;
            // Upstream duration is an integer; tolerate rounding and small A/V tails.
            (actual - wanted).abs() > (wanted * 0.02).clamp(1.0, 4.0)
        }) {
            return Err(media_error(
                "Result duration did not match the YouTube video",
            ));
        }
        Ok(VerifiedMedia {
            demuxer: probe.demuxer,
            duration_seconds: Some(actual),
            audio_codec: probe.audio_codec,
            video_codec: probe.video_codec,
            has_video,
            has_audio,
        })
    }

    async fn probe(&self, path: &Path, token: &CancellationToken) -> Result<Probe> {
        safe_file(path)
            .await?
            .filter(|m| m.len() > 0)
            .ok_or_else(|| media_error("Media input is empty or missing"))?;
        let mut cmd = command(&self.config.ffprobe);
        cmd.args([
            "-v",
            "error",
            "-max_alloc",
            "67108864",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            DEMUXERS,
            "-probesize",
            "8000000",
            "-analyzeduration",
            "8000000",
            "-show_entries",
            "stream=index,codec_type,codec_name,duration,width,height:stream_disposition=attached_pic:format=duration,format_name",
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
        let bytes = run(
            cmd,
            token,
            Duration::from_secs(self.config.timeout_seconds.min(30)),
            None,
        )
        .await?;
        let document: Value =
            serde_json::from_slice(&bytes).map_err(|_| media_error("Invalid ffprobe output"))?;
        let mut result = Probe {
            audio: None,
            video: None,
            duration: None,
            demuxer: document
                .pointer("/format/format_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect(),
            audio_codec: None,
            video_codec: None,
            width: None,
            height: None,
        };
        if let Some(streams) = document.get("streams").and_then(Value::as_array) {
            for s in streams {
                let Some(i) = s
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|i| u32::try_from(i).ok())
                else {
                    continue;
                };
                let codec = || {
                    s.get("codec_name")
                        .and_then(Value::as_str)
                        .map(|code| code.chars().take(80).collect())
                };
                match s.get("codec_type").and_then(Value::as_str) {
                    Some("video")
                        if s.pointer("/disposition/attached_pic")
                            .and_then(Value::as_u64)
                            != Some(1)
                            && result.video.is_none() =>
                    {
                        result.video = Some(i);
                        result.video_codec = codec();
                        result.width = s.get("width").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
                        result.height = s.get("height").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
                    }
                    Some("audio") if result.audio.is_none() => {
                        result.audio = Some(i);
                        result.audio_codec = codec();
                    }
                    _ => continue,
                }
            }
        }
        result.duration = document
            .pointer("/format/duration")
            .and_then(Value::as_str)
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0);
        Ok(result)
    }
}

fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn run(
    mut cmd: Command,
    token: &CancellationToken,
    duration: Duration,
    progress: Option<(&ProcessingProgress, f64)>,
) -> Result<Vec<u8>> {
    if token.is_cancelled() {
        return Err(Error::cancelled());
    }
    let mut child = cmd.spawn().map_err(|_| {
        media_error("Could not launch FFmpeg or ffprobe; check executable configuration")
    })?;
    let stdout = child.stdout.take().ok_or_else(Error::internal)?;
    let stderr = child.stderr.take().ok_or_else(Error::internal)?;
    let read = async {
        let (status, data, _) = tokio::try_join!(
            child.wait(),
            read_output(stdout, progress),
            read_output(stderr, None)
        )?;
        if !status.success() {
            return Err(media_error(
                "FFmpeg/ffprobe rejected the media or output options",
            ));
        }
        Ok(data)
    };
    let result = tokio::select! {
        biased;
        () = token.cancelled() => Err(Error::cancelled()),
        result = timeout(duration, read) => result.unwrap_or_else(|_| Err(media_error("FFmpeg/ffprobe timed out"))),
    };
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    result
}

async fn read_output(
    mut reader: impl AsyncRead + Unpin,
    progress: Option<(&ProcessingProgress, f64)>,
) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut line = Vec::new();
    let mut buffer = [0; 8 * 1024];
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        if let Some((meter, duration)) = progress {
            for &b in &buffer[..n] {
                if b == b'\n' {
                    if let Ok(text) = std::str::from_utf8(&line)
                        && let Some(value) = text.trim().strip_prefix("out_time_us=")
                        && let Ok(micros) = value.parse::<u64>()
                    {
                        meter.update((micros as f64 / 10_000.0 / duration) as u32);
                    }
                    line.clear();
                } else if line.len() < 512 {
                    line.push(b);
                }
            }
        } else {
            data.extend_from_slice(&buffer[..n.min(MAX_CAPTURE.saturating_sub(data.len()))]);
        }
    }
    Ok(data)
}
