//! Opt-in trusted external YouTube adapter. No signed URL leaves this module.
use crate::child_tree::Tree;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::{OsString, OsStr},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use streamforge_core::{
    Code, Error, Result, Stage,
    config::{Config, YoutubeBackend},
    fs::{safe_dir_exists, safe_file},
    model::{Format, MediaInfo, Protocol},
};
use streamforge_download::LocalTrack;
use streamforge_extractors::youtube_video_id;
use tokio::{fs, io::{AsyncRead, AsyncReadExt}, process::Command};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const RUNTIME_LIMIT: u64 = 512 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;
const META_PREFIX: &str = "SF_META";
const DONE_PREFIX: &str = "SF_DONE";
const ID_PREFIX: &str = "ext-";

#[derive(Clone)]
pub struct ExternalYoutube {
    cfg: Config,
    exe: PathBuf,
    node: PathBuf,
    ffmpeg_dir: PathBuf,
    checksum: String,
}

impl ExternalYoutube {
    pub async fn from_config(cfg: &Config) -> Result<Option<Self>> {
        if cfg.youtube.backend == YoutubeBackend::Native { return Ok(None); }
        if !cfg!(any(windows, target_os = "linux")) {
            return Err(Error::unsupported("External YouTube process containment is supported only on Windows and Linux"));
        }
        cfg.youtube.validate(&cfg.media, &cfg.network)?;
        let exe = cfg.youtube.executable.clone().ok_or_else(Error::internal)?;
        let node = cfg.youtube.node.clone().ok_or_else(Error::internal)?;
        let checksum = cfg.youtube.sha256.clone().ok_or_else(Error::internal)?;
        let ffmpeg_dir = cfg.media.ffmpeg.parent().ok_or_else(Error::internal)?.to_owned();
        if cfg.media.ffprobe.parent() != Some(ffmpeg_dir.as_path())
            || cfg.media.ffmpeg.file_stem() != Some(OsStr::new("ffmpeg"))
            || cfg.media.ffprobe.file_stem() != Some(OsStr::new("ffprobe"))
        {
            return Err(Error::invalid("External YouTube requires FFmpeg and ffprobe in the same explicitly configured directory"));
        }
        for path in [&exe, &node, &cfg.media.ffmpeg, &cfg.media.ffprobe] {
            if !path.is_absolute() || safe_file(path).await?.is_none() {
                return Err(Error::invalid("External YouTube requires installed absolute executable paths"));
            }
            #[cfg(windows)]
            if !path.extension().and_then(OsStr::to_str).is_some_and(|s| s.eq_ignore_ascii_case("exe")) {
                return Err(Error::invalid("External YouTube requires native executable files on Windows"));
            }
        }
        if node.to_str().is_none() {
            return Err(Error::invalid("External Node path must be valid Unicode"));
        }
        let adapter = Self { cfg: cfg.clone(), exe, node, ffmpeg_dir, checksum };
        adapter.verify_binary().await?;
        Ok(Some(adapter))
    }

    async fn verify_binary(&self) -> Result<()> {
        let meta = safe_file(&self.exe).await?
            .filter(|m| m.len() > 0 && m.len() <= 256 * 1024 * 1024)
            .ok_or_else(|| Error::invalid("External extractor is missing or oversized"))?;
        let mut file = fs::File::open(&self.exe).await?;
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).await?;
            if count == 0 { break; }
            bytes += count as u64;
            if bytes > meta.len() { return Err(Error::invalid("External extractor changed during verification")); }
            hash.update(&buffer[..count]);
        }
        if bytes != meta.len() || !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&self.checksum) {
            return Err(Error::invalid("External extractor SHA256 does not match the operator's pinned checksum"));
        }
        Ok(())
    }

    fn base_command(&self, id: &str, private: &Scratch) -> Result<Command> {
        #[cfg(windows)]
        let runtime = windows_runtime_env_path(&private.runtime)?;
        #[cfg(not(windows))]
        let runtime = private.runtime.as_path();
        let mut cmd = Command::new(&self.exe);
        cmd.env_clear().current_dir(&private.out).stdin(Stdio::null())
            .stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        cmd.env("HOME", &private.home).env("USERPROFILE", &private.home)
            .env("APPDATA", &private.home).env("LOCALAPPDATA", &private.home)
            .env("XDG_CONFIG_HOME", &private.home).env("XDG_CACHE_HOME", &private.home)
            .env("TEMP", &runtime).env("TMP", &runtime)
            .env("TMPDIR", &runtime).env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8");
        let mut paths = vec![self.node.parent().ok_or_else(Error::internal)?.to_owned(),
                             self.ffmpeg_dir.clone()];
        #[cfg(windows)]
        {
            let system = std::env::var_os("SystemRoot").map(PathBuf::from)
                .filter(|p| p.is_absolute()).ok_or_else(|| Error::invalid("Windows SystemRoot is unavailable"))?;
            cmd.env("SystemRoot", &system).env("WINDIR", &system).env("PATHEXT", ".EXE;.COM");
            paths.push(system.join("System32"));
        }
        #[cfg(unix)]
        { paths.extend([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]); }
        cmd.env("PATH", std::env::join_paths(paths).map_err(|_| Error::invalid("Invalid executable path"))?);
        cmd.args([
            "--ignore-config", "--no-plugin-dirs", "--no-remote-components",
            "--no-js-runtimes", "--no-cache-dir", "--no-mark-watched", "--no-playlist",
            "--xff", "never", "--no-progress", "--no-overwrites", "--no-continue",
            "--no-check-formats", "--retries", "0", "--fragment-retries", "0", "--extractor-retries", "0",
            "--concurrent-fragments", "1", "--no-mtime", "--age-limit", "0",
        ]);
        let mut runtime = OsString::from("node:");
        runtime.push(&self.node);
        cmd.arg("--js-runtimes").arg(runtime)
            .arg("--ffmpeg-location").arg(&self.ffmpeg_dir)
            .arg("--socket-timeout").arg(self.cfg.network.read_timeout_seconds.to_string())
            .arg("--limit-rate").arg(self.cfg.youtube.bytes_per_second.to_string())
            .arg("--match-filters").arg(format!(
                "id={id} & duration<={} & !is_live", self.cfg.youtube.max_duration_seconds
            ));
        if let Some(proxy) = self.cfg.network.proxy_url()? {
            cmd.arg("--proxy").arg(proxy.as_str());
        } else {
            // Explicit empty proxy disables ambient/system proxy discovery.
            cmd.args(["--proxy", ""]);
        }
        if let Some(ip) = self.cfg.network.outbound_bind()? {
            cmd.arg("--source-address").arg(ip.to_string());
        }
        Ok(cmd)
    }

    pub async fn extract(&self, input: &str, token: &CancellationToken) -> Result<MediaInfo> {
        self.extract_in(input, &std::env::temp_dir(), token).await
    }

    pub async fn extract_in(&self, input: &str, parent: &Path, token: &CancellationToken) -> Result<MediaInfo> {
        let id = youtube_video_id(input)?;
        let scratch = Scratch::new(parent)?;
        let mut cmd = self.base_command(&id, &scratch)?;
        cmd.args(["--skip-download", "--dump-single-json", "--"])
            .arg(canonical_watch(&id));
        let data = self.run(cmd, &scratch, 0, self.cfg.limits.max_metadata_bytes,
            Duration::from_secs(self.cfg.limits.job_timeout_seconds.min(60)), token)
            .await.map_err(|e| e.at(Stage::PlayerRequest))?;
        if fs::read_dir(&scratch.out).await?.next_entry().await?.is_some() {
            return Err(Error::new(Code::UpstreamRejected, "Metadata-only extractor unexpectedly produced files").at(Stage::PlayerRequest));
        }
        let document: Value = serde_json::from_slice(&data)
            .map_err(|_| Error::new(Code::UpstreamRejected, "External extractor returned invalid metadata").at(Stage::PlayerParse))?;
        parse_metadata(&self.cfg, &id, &document).map_err(|e| e.at(Stage::PlayerParse))
    }

    pub async fn download(
        &self, id: &str, selected: &Format, duration: Option<u64>,
        directory: &Path, max_bytes: u64, token: &CancellationToken,
    ) -> Result<LocalTrack> {
        if !valid_id(id) || !selected.available || max_bytes == 0 {
            return Err(Error::invalid("Invalid external download selection"));
        }
        let raw_id = selected.id.strip_prefix(ID_PREFIX).filter(|s| safe_format_id(s))
            .ok_or_else(|| Error::new(Code::ResourceChanged, "External YouTube format identity changed"))?;
        let ext = selected.container.as_deref().and_then(media_ext)
            .ok_or_else(|| Error::unsupported("External format container is not supported"))?;
        if selected.bytes.is_some_and(|b| b > max_bytes) {
            return Err(Error::limit("Selected format exceeds the configured file size"));
        }
        let scratch = Scratch::new(directory)?;
        let mut cmd = self.base_command(id, &scratch)?;
        configure_download_command(&mut cmd, id, raw_id, selected, max_bytes);
        let data = self.run(cmd, &scratch, max_bytes, 8192,
            Duration::from_secs(self.cfg.limits.job_timeout_seconds), token).await?;
        validate_receipt(id, selected, duration, &data)?;
        let name = format!("sample.{ext}");
        let path = only_artifact(&scratch.out, &name, max_bytes).await?;
        let bytes = safe_file(&path).await?.ok_or_else(Error::internal)?.len();
        validate_downloaded_size(selected, bytes)?;
        let destination = directory.join(format!("track-{}.{ext}", Uuid::new_v4()));
        fs::rename(&path, &destination).await?;
        Ok(LocalTrack { path: destination, ext, bytes })
    }

    async fn run(
        &self, mut cmd: Command, private: &Scratch, max_bytes: u64, max_stdout: usize,
        deadline: Duration, token: &CancellationToken,
    ) -> Result<Vec<u8>> {
        if token.is_cancelled() { return Err(Error::cancelled()); }
        self.verify_binary().await?;
        if token.is_cancelled() { return Err(Error::cancelled()); }
        let (mut child, mut tree) = Tree::spawn(&mut cmd)
            .map_err(|_| Error::invalid("Could not start the pinned external extractor in its private process tree"))?;
        let stdout = child.stdout.take().ok_or_else(Error::internal)?;
        let stderr = child.stderr.take().ok_or_else(Error::internal)?;
        let mut result = {
            let operation = async {
                let (status, output, errors) = tokio::try_join!(
                    async {
                        tree.wait_quiesced(&mut child).await.map_err(|_| Error::new(
                            Code::UpstreamRejected, "External process family did not quiesce",
                        ))
                    },
                    read_bounded(stdout, max_stdout), read_bounded(stderr, MAX_STDERR)
                )?;
                if !status.success() { return Err(child_error(&errors)); }
                Ok(output)
            };
            tokio::pin!(operation);
            let timer = tokio::time::sleep(deadline);
            tokio::pin!(timer);
            let mut interval = tokio::time::interval(Duration::from_millis(200));
            loop {
                tokio::select! {
                    biased;
                    () = token.cancelled() => break Err(Error::cancelled()),
                    () = &mut timer => break Err(Error::new(Code::Timeout, "External extractor timed out")),
                    result = &mut operation => break result,
                    _ = interval.tick() => {
                        if let Err(error) = private.check_budget(max_bytes).await {
                            break Err(error);
                        }
                    }
                }
            }
        };
        if result.is_err() && tree.abort(&mut child).await.is_err() {
            result = Err(Error::new(Code::UpstreamRejected, "External process family could not be safely stopped"));
        }
        // A successful wait guarantees that no live member of the private
        // job/group remains. No budget or artifact validation precedes this.
        drop(tree);
        let output = result?;
        private.check_budget(max_bytes).await?;
        Ok(output)
    }
}

fn exact_http_size(selected: &Format) -> Option<u64> {
    if selected.protocol == Protocol::Http { selected.bytes } else { None }
}

fn configure_download_command(cmd: &mut Command, id: &str, raw_id: &str, selected: &Format, max_bytes: u64) {
    // yt-dlp's automatic container fixups can rewrite a verified HTTP input
    // (e.g. M4A/DASH audio) before after_move. Preserve its pinned byte size
    // and let StreamForge's existing media pipeline handle final muxing.
    // Approximate/unknown-size HTTP and manifest behavior remain unchanged.
    if exact_http_size(selected).is_some() {
        cmd.args(["--fixup", "never"]);
    }
    cmd.arg("--max-filesize").arg(max_bytes.to_string())
        .arg("--format").arg(raw_id)
        .args(["--no-simulate", "--print",
            "before_dl:SF_META %(id)s %(format_id)s %(ext)s %(protocol)s %(vcodec)s %(acodec)s %(width)s %(height)s %(fps)s %(duration)s",
            "--print", "after_move:SF_DONE %(id)s %(format_id)s %(ext)s",
            "--output", "sample.%(ext)s", "--"])
        .arg(canonical_watch(id));
}

fn validate_downloaded_size(selected: &Format, bytes: u64) -> Result<()> {
    if exact_http_size(selected).is_some_and(|n| n != bytes) {
        return Err(Error::new(Code::ResourceChanged, "External media size changed"));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn canonical_watch(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

// Exclude selector keywords/operators rather than allowing arbitrary -f
// syntax. Prefix in the API also separates native and external durable pins.
fn safe_format_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.as_bytes()[0].is_ascii_digit()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn media_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "mp4" => Some("mp4"), "m4a" => Some("m4a"), "webm" => Some("webm"),
        "mkv" => Some("mkv"), "ts" => Some("ts"), "mp3" => Some("mp3"),
        "ogg" => Some("ogg"), "aac" => Some("aac"), _ => None,
    }
}
fn protocol(value: &str) -> Option<Protocol> {
    match value {
        "https" => Some(Protocol::Http),
        "m3u8" | "m3u8_native" => Some(Protocol::Hls),
        "http_dash_segments" => Some(Protocol::Dash),
        _ => None,
    }
}
fn codec(value: &Value) -> Option<&str> {
    let code = value.as_str()?;
    (!code.is_empty() && code.len() <= 80 && code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))).then_some(code)
}
fn has_codec(value: Option<&str>) -> Option<bool> { value.map(|code| code != "none") }
fn number(value: &Value) -> Option<u32> {
    let n = value.as_f64()?;
    (n.is_finite() && n > 0.0 && n <= u32::MAX as f64).then(|| n.round() as u32)
}
fn restricted(document: &Value) -> bool {
    document.get("has_drm").is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        || document.get("age_limit").and_then(Value::as_u64).is_some_and(|n| n > 0)
        || document.get("is_live").and_then(Value::as_bool) == Some(true)
        || document.get("live_status").and_then(Value::as_str).is_some_and(|s| matches!(s, "is_live" | "is_upcoming" | "post_live"))
        || document.get("availability").and_then(Value::as_str).is_some_and(|s| matches!(s,
            "private" | "premium_only" | "subscriber_only" | "needs_auth"))
}
fn bounded(value: &Value, limit: usize) -> Option<String> {
    Some(value.as_str()?.chars().filter(|c| !c.is_control()).take(limit).collect())
}
fn parse_metadata(cfg: &Config, id: &str, document: &Value) -> Result<MediaInfo> {
    if document.get("id").and_then(Value::as_str) != Some(id)
        || document.get("_type").and_then(Value::as_str).is_some_and(|s| s != "video")
        || document.get("extractor_key").and_then(Value::as_str).is_some_and(|s| s != "Youtube")
    {
        return Err(Error::new(Code::UpstreamRejected, "External metadata did not identify this YouTube video"));
    }
    if restricted(document) {
        return Err(Error::new(Code::AccessRestricted, "External metadata indicates a protected, restricted or live video"));
    }
    let raw_duration = document.get("duration").and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d > 0.0 && *d <= cfg.youtube.max_duration_seconds as f64)
        .ok_or_else(|| Error::limit("External video duration is missing or exceeds the configured limit"))?;
    let duration = raw_duration.round().max(1.0) as u64;
    let entries = document.get("formats").and_then(Value::as_array)
        .ok_or_else(|| Error::new(Code::UpstreamRejected, "External metadata lacks format descriptions"))?;
    if entries.len() > 512 {
        return Err(Error::limit("External format list exceeds the configured safety limit"));
    }
    let mut duplicates = HashSet::new();
    let mut seen = HashSet::new();
    for item in entries {
        if let Some(raw) = item.get("format_id").and_then(Value::as_str).filter(|id| safe_format_id(id))
            && !seen.insert(raw) { duplicates.insert(raw); }
    }
    let mut formats = vec![];
    for item in entries {
        let Some(raw) = item.get("format_id").and_then(Value::as_str)
            .filter(|id| safe_format_id(id) && !duplicates.contains(id)) else { continue; };
        let Some(ext) = item.get("ext").and_then(Value::as_str).and_then(media_ext) else { continue; };
        let Some(protocol) = item.get("protocol").and_then(Value::as_str).and_then(protocol) else { continue; };
        let v = codec(&item["vcodec"]);
        let a = codec(&item["acodec"]);
        let (has_video, has_audio) = (has_codec(v), has_codec(a));
        if has_video != Some(true) && has_audio != Some(true) { continue; }
        let mut format = Format::new(format!("{ID_PREFIX}{raw}"), protocol);
        format.container = Some(ext.into());
        format.has_video = has_video;
        format.has_audio = has_audio;
        format.codecs = [v, a].into_iter().flatten().filter(|s| *s != "none").map(str::to_owned).collect();
        format.width = number(&item["width"]);
        format.height = number(&item["height"]);
        format.fps = number(&item["fps"]);
        format.bitrate = item["tbr"].as_f64().filter(|n| n.is_finite() && *n > 0.0 && *n <= 1e9)
            .map(|n| (n * 1000.0).round() as u64);
        // Only exact filesize is a binding; approximate sizes are not.
        format.bytes = item["filesize"].as_u64().filter(|n| *n > 0);
        let unavailable = if restricted(item) { Some("protected_stream") }
            else if has_video == Some(true) && format.video_resolution().is_none_or(|h| h > cfg.youtube.max_height) {
                Some("quality_limit")
            } else if format.bytes.is_some_and(|n| n > cfg.limits.max_artifact_bytes) {
                Some("file_size_limit")
            } else { None };
        format.available = unavailable.is_none();
        format.unavailable_reason = unavailable.map(str::to_owned);
        formats.push(format);
    }
    let unavailable_reason = (!formats.iter().any(|f| f.available)
        && entries.iter().any(restricted)).then(|| "protected_stream".into());
    Ok(MediaInfo {
        platform: "youtube".into(), id: Some(id.into()),
        title: bounded(&document["title"], 500).unwrap_or_else(|| "YouTube video".into()),
        author: bounded(&document["uploader"], 250),
        description: None, duration_seconds: Some(duration), formats, unavailable_reason,
        captions: vec![], thumbnails: vec![],
    })
}

fn validate_receipt(id: &str, selected: &Format, duration: Option<u64>, data: &[u8]) -> Result<()> {
    let invalid = || Error::new(Code::ResourceChanged, "External extractor did not confirm the selected format");
    let text = std::str::from_utf8(data).map_err(|_| invalid())?;
    let mut lines = text.lines();
    let before: Vec<_> = lines.next().ok_or_else(invalid)?.split_ascii_whitespace().collect();
    let after: Vec<_> = lines.next().ok_or_else(invalid)?.split_ascii_whitespace().collect();
    let raw = selected.id.strip_prefix(ID_PREFIX).ok_or_else(invalid)?;
    let ext = selected.container.as_deref().ok_or_else(invalid)?;
    if before.len() != 11 || after.len() != 4 || lines.any(|l| !l.trim().is_empty())
        || before[..4] != [META_PREFIX, id, raw, ext]
        || after[..] != [DONE_PREFIX, id, raw, ext]
        || protocol(before[4]) != Some(selected.protocol)
    { return Err(invalid()); }
    let v = (before[5] != "NA").then_some(before[5]);
    let a = (before[6] != "NA").then_some(before[6]);
    let actual_codecs: Vec<_> = [v,a].into_iter().flatten().filter(|s| *s != "none").collect();
    let expected_codecs: Vec<_> = selected.codecs.iter().map(String::as_str).collect();
    if selected.has_video.is_some_and(|want| has_codec(v) != Some(want))
        || selected.has_audio.is_some_and(|want| has_codec(a) != Some(want))
        || actual_codecs != expected_codecs
    { return Err(invalid()); }
    for (index, expected) in [(7, selected.width), (8, selected.height), (9, selected.fps)] {
        if let Some(expected) = expected {
            let actual = before[index].parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n.round() as u32);
            if actual != Some(expected) { return Err(invalid()); }
        }
    }
    if let Some(duration) = duration {
        let actual = before[10].parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0);
        if actual.is_none_or(|d| (d - duration as f64).abs() > 1.0) { return Err(invalid()); }
    }
    Ok(())
}

fn child_error(stderr: &[u8]) -> Error {
    // Whitelist only fixed diagnostic messages. Never include a URL, child
    // output, signed query, cookies, or any arbitrary upstream text.
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if ["sign in", "private video", "drm protected", "members-only", "age-restricted"]
        .iter().any(|s| text.contains(*s))
    {
        Error::new(Code::AccessRestricted, "External extractor reported restricted playback")
    } else {
        Error::new(Code::UpstreamRejected, "External extractor failed; no alternate backend or format was attempted")
    }
}

async fn read_bounded(mut reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 { return Ok(data); }
        if n > limit.saturating_sub(data.len()) {
            return Err(Error::limit("External extractor produced excessive diagnostic data"));
        }
        data.extend_from_slice(&buffer[..n]);
    }
}

struct Scratch { root: PathBuf, out: PathBuf, home: PathBuf, runtime: PathBuf }
impl Scratch {
    fn new(parent: &Path) -> Result<Self> {
        let root = parent.join(format!("sf-external-{}", Uuid::new_v4()));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&root)?;
        let scratch = Self { out: root.join("output"), home: root.join("home"), runtime: root.join("runtime"), root };
        for path in [&scratch.out, &scratch.home, &scratch.runtime] { builder.create(path)?; }
        Ok(scratch)
    }
    async fn check_budget(&self, max_bytes: u64) -> Result<()> {
        directory_budget(&self.out, max_bytes, false).await?;
        directory_budget(&self.home, RUNTIME_LIMIT / 2, true).await?;
        directory_budget(&self.runtime, RUNTIME_LIMIT, true).await
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
}

// Windows canonicalizes the queue's storage root to a verbatim path. The
// standalone extractor's PyInstaller bootloader cannot use that spelling
// for TMP/TEMP. Only pass a conventional spelling of the *same* private
// runtime directory; keep the canonical paths for storage and accounting.
#[cfg(windows)]
fn windows_runtime_env_path(path: &Path) -> Result<PathBuf> {
    let bad_path = || Error::invalid(
        "External extractor needs a short, ordinary Windows runtime path on a local drive",
    );
    let plain = windows_runtime_candidate(path).ok_or_else(bad_path)?;
    let actual = std::fs::canonicalize(&plain).map_err(|_| bad_path())?;
    let expected = std::fs::canonicalize(path).map_err(|_| bad_path())?;
    if actual != expected { return Err(bad_path()); }
    Ok(plain)
}

#[cfg(windows)]
fn windows_runtime_candidate(path: &Path) -> Option<PathBuf> {
    use std::{os::windows::ffi::OsStrExt, path::{Component, Prefix}};

    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else { return None; };
    let drive = match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
        _ => return None,
    };
    if parts.next() != Some(Component::RootDir) { return None; }
    let mut plain = PathBuf::from(format!("{}:\\", char::from(drive)));
    let mut has_component = false;
    for part in parts {
        let Component::Normal(name) = part else { return None; };
        let text = name.to_str()?;
        // Never reinterpret components that have special DOS path semantics.
        if text.ends_with('.') || text.ends_with(' ') ||
            text.chars().any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        { return None; }
        let stem = text.split('.').next()?.trim_end_matches(' ').to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$")
            || stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|suffix| matches!(suffix, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
        { return None; }
        plain.push(name);
        has_component = true;
    }
    // Leave room for the bootloader's temporary child directory within MAX_PATH.
    (has_component && plain.as_os_str().encode_wide().count() < 248).then_some(plain)
}

async fn directory_budget(root: &Path, limit: u64, nested: bool) -> Result<()> {
    let mut todo = vec![(root.to_owned(), 0usize)];
    let mut bytes = 0u64;
    let mut count = 0usize;
    while let Some((path, depth)) = todo.pop() {
        if !safe_dir_exists(&path).await? { continue; }
        let mut entries = match fs::read_dir(path).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            };
            count += 1;
            if count > 10_000 || depth > 12 { return Err(Error::limit("External scratch directory exceeds limits")); }
            let p = entry.path();
            let kind = match entry.file_type().await {
                Ok(kind) => kind,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if kind.is_dir() {
                if !nested { return Err(Error::invalid("External extractor created an unexpected directory")); }
                todo.push((p, depth + 1));
            } else if let Some(meta) = safe_file(&p).await? {
                bytes = bytes.saturating_add(meta.len());
                if bytes > limit { return Err(Error::limit("External scratch files exceed configured limits")); }
            }
        }
    }
    Ok(())
}

async fn only_artifact(directory: &Path, name: &str, max_bytes: u64) -> Result<PathBuf> {
    if !safe_dir_exists(directory).await? { return Err(Error::internal()); }
    let mut entries = fs::read_dir(directory).await?;
    let entry = entries.next_entry().await?.ok_or_else(|| Error::new(Code::UpstreamRejected, "External extractor produced no media file"))?;
    if entry.file_name() != OsStr::new(name) || entries.next_entry().await?.is_some() {
        return Err(Error::new(Code::UpstreamRejected, "External extractor produced unexpected files"));
    }
    let path = entry.path();
    if safe_file(&path).await?.is_none_or(|m| m.len() == 0 || m.len() > max_bytes) {
        return Err(Error::limit("External media file is missing, empty or oversized"));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use streamforge_core::model::JobRequest;
    use streamforge_extractors::select_external_youtube;

    const ID: &str = "AbcDEfghi_1";
    fn document() -> Value {
        json!({
            "id":ID,"extractor_key":"Youtube","title":"Synthetic fixture",
            "duration":30,"is_live":false,"availability":"public",
            "formats":[
                {"format_id":"18","ext":"mp4","protocol":"https","vcodec":"avc1.42001E",
                 "acodec":"mp4a.40.2","width":640,"height":360,"fps":30,
                 "filesize_approx":932419,"has_drm":false,"url":"https://example.invalid/?fixture-secret",
                 "http_headers":{"Cookie":"fixture-secret"}},
                {"format_id":"140","ext":"m4a","protocol":"https","vcodec":"none","acodec":"mp4a.40.2","filesize":493900},
                {"format_id":"139-drc","ext":"m4a","protocol":"https","vcodec":"none","acodec":"mp4a.40.2"},
                {"format_id":"135","ext":"mp4","protocol":"https","vcodec":"avc1.4d401f","acodec":"none","height":480},
                {"format_id":"136","ext":"mp4","protocol":"https","vcodec":"avc1","acodec":"none","height":4321},
                {"format_id":"99","ext":"mp4","protocol":"https","vcodec":"avc1","height":360,"has_drm":true},
                {"format_id":"sb0","ext":"mhtml","protocol":"mhtml","vcodec":"none","acodec":"none"},
                {"format_id":"18+140","ext":"mp4","protocol":"https","vcodec":"avc1","acodec":"mp4a"}
            ]
        })
    }

    #[test]
    fn metadata_whitelist_exact_ids_and_pinned_quality() {
        let cfg = Config::default();
        let info = parse_metadata(&cfg, ID, &document()).unwrap();
        assert_eq!(info.formats.len(), 6);
        assert!(info.formats[0].available);
        assert_eq!(info.formats[0].id, "ext-18");
        assert_eq!(info.formats[0].bytes, None); // approximate is not exact
        assert_eq!(info.formats[1].bytes, Some(493900));
        assert_eq!(info.formats[2].id, "ext-139-drc");
        assert_eq!(info.formats[4].unavailable_reason.as_deref(), Some("quality_limit"));
        assert_eq!(info.formats[5].unavailable_reason.as_deref(), Some("protected_stream"));
        let public = serde_json::to_string(&info).unwrap();
        assert!(!public.contains("fixture-secret"));
        assert!(!public.contains("http_headers"));
        let mut req: JobRequest = serde_json::from_value(json!({"url":format!("https://youtu.be/{ID}")})).unwrap();
        let max_bytes = cfg.limits.max_artifact_bytes;
        let (picked, _) = select_external_youtube(&info, &req, &[], max_bytes).unwrap();
        assert_eq!(picked[0].id, "ext-18");
        req.format_ids = vec!["ext-136".into()];
        assert!(select_external_youtube(&info, &req, &[], max_bytes).is_err());
        let mut changed = info.clone();
        changed.formats[0].height = Some(480);
        assert_eq!(select_external_youtube(&changed, &req, &picked, max_bytes).unwrap_err().code, Code::ResourceChanged);
        let mut native = picked.clone();
        native[0].id = "18".into();
        assert_eq!(select_external_youtube(&info, &req, &native, max_bytes).unwrap_err().code, Code::ResourceChanged);
        let mut duplicate = document();
        duplicate["formats"].as_array_mut().unwrap().push(document()["formats"][0].clone());
        let duplicate = parse_metadata(&cfg, ID, &duplicate).unwrap();
        assert!(duplicate.formats.iter().all(|f| f.id != "ext-18"));
        let mut restricted_doc = document();
        restricted_doc["availability"] = json!("private");
        assert_eq!(parse_metadata(&cfg, ID, &restricted_doc).unwrap_err().code, Code::AccessRestricted);
    }

    #[test]
    fn external_quality_cap_counts_the_short_side_and_preserves_receipt_dimensions() {
        let cfg = Config::default();
        assert_eq!(cfg.youtube.max_height, 4320);
        let mut metadata = document();
        let formats = metadata["formats"].as_array_mut().unwrap();
        for (id, width, height) in [
            ("901-portrait", Some(1080), 1920),
            ("902-landscape", Some(1920), 1080),
            ("903-above-cap", Some(4321), 7681),
            ("904-no-width", None, 1080),
            ("905-no-width-above-cap", None, 4321),
            ("906-zero-height", Some(1080), 0),
        ] {
            formats.push(json!({
                "format_id": id, "ext": "mp4", "protocol": "https", "vcodec": "avc1",
                "acodec": "none", "width": width, "height": height
            }));
        }
        let info = parse_metadata(&cfg, ID, &metadata).unwrap();
        let get = |id: &str| info.formats.iter().find(|f| f.id == id).unwrap();
        for id in ["ext-901-portrait", "ext-902-landscape", "ext-904-no-width"] {
            assert!(get(id).available, "{id}");
        }
        for id in ["ext-903-above-cap", "ext-905-no-width-above-cap", "ext-906-zero-height"] {
            assert_eq!(get(id).unavailable_reason.as_deref(), Some("quality_limit"), "{id}");
        }
        let portrait = get("ext-901-portrait");
        assert_eq!((portrait.width, portrait.height), (Some(1080), Some(1920)));
        assert_eq!(portrait.video_resolution(), Some(1080));
    }

    #[test]
    fn child_receipt_binds_exact_format_and_metadata() {
        let f = parse_metadata(&Config::default(), ID, &document()).unwrap().formats.remove(0);
        let good = format!("SF_META {ID} 18 mp4 https avc1.42001E mp4a.40.2 640 360 30 30.0\nSF_DONE {ID} 18 mp4\n");
        assert!(validate_receipt(ID, &f, Some(30), good.as_bytes()).is_ok());
        for malformed in [
            good.replace(" 18 ", " 135 "),
            good.replace(" 360 ", " 480 "),
            good.replace("avc1.42001E", "vp9"),
            good.replace(" 30.0", " 15.0"),
            good.replace("SF_DONE", "not_done"),
            format!("{good}fixture-secret\n"),
        ] {
            let error = validate_receipt(ID, &f, Some(30), malformed.as_bytes()).unwrap_err();
            assert_eq!(error.code, Code::ResourceChanged);
            assert!(!serde_json::to_string(&error).unwrap().contains("fixture-secret"));
        }
        let error = child_error(b"ERROR: private video; https://example.invalid/?fixture-secret");
        assert_eq!(error.code, Code::AccessRestricted);
        assert!(!serde_json::to_string(&error).unwrap().contains("fixture-secret"));
    }

    #[test]
    fn exact_http_download_preserves_pinned_bytes_without_changing_manifest_fixups() {
        let config = Config::default();
        let info = parse_metadata(&config, ID, &document()).unwrap();
        let mut selected = info.formats.into_iter().find(|f| f.id == "ext-140").unwrap();
        let expected = 493_900;
        assert_eq!(selected.bytes, Some(expected));
        for (protocol, bytes, bound) in [
            (Protocol::Http, Some(expected), true),
            (Protocol::Http, None, false),
            (Protocol::Hls, Some(expected), false),
            (Protocol::Dash, Some(expected), false),
        ] {
            selected.protocol = protocol;
            selected.bytes = bytes;
            let mut cmd = Command::new("not-executed");
            configure_download_command(&mut cmd, ID, "140", &selected, 1_000_000);
            let args: Vec<_> = cmd.as_std().get_args().map(|s| s.to_string_lossy().into_owned()).collect();
            assert_eq!(args.windows(2).any(|w| w == ["--fixup", "never"]), bound);
            assert_eq!(args.iter().filter(|s| *s == "--fixup").count(), usize::from(bound));
            assert!(args.windows(2).any(|w| w == ["--format", "140"]));
            assert!(args.windows(2).any(|w| w == ["--max-filesize", "1000000"]));
            assert!(args.iter().any(|a| a == "after_move:SF_DONE %(id)s %(format_id)s %(ext)s"));
            assert_eq!(args[args.len() - 2], "--");
            assert_eq!(args.last().unwrap(), &canonical_watch(ID));
            assert!(validate_downloaded_size(&selected, expected).is_ok());
            if bound {
                assert_eq!(
                    validate_downloaded_size(&selected, expected - 363).unwrap_err().code,
                    Code::ResourceChanged,
                );
                assert_eq!(
                    validate_downloaded_size(&selected, expected + 1).unwrap_err().code,
                    Code::ResourceChanged,
                );
            } else {
                assert!(validate_downloaded_size(&selected, expected - 363).is_ok());
            }
        }
    }

    #[tokio::test]
    async fn private_output_requires_exact_single_regular_artifact() {
        let scratch = Scratch::new(&std::env::temp_dir()).unwrap();
        fs::write(scratch.out.join("sample.mp4"), b"synthetic").await.unwrap();
        assert!(only_artifact(&scratch.out, "sample.mp4", 100).await.is_ok());
        assert!(only_artifact(&scratch.out, "sample.mp4", 2).await.is_err());
        fs::write(scratch.out.join("sample.mp4.part"), b"partial").await.unwrap();
        assert!(only_artifact(&scratch.out, "sample.mp4", 100).await.is_err());
        fs::remove_file(scratch.out.join("sample.mp4.part")).await.unwrap();
        #[cfg(unix)]
        {
            fs::remove_file(scratch.out.join("sample.mp4")).await.unwrap();
            std::os::unix::fs::symlink(scratch.home.join("outside"), scratch.out.join("sample.mp4")).unwrap();
            assert!(only_artifact(&scratch.out, "sample.mp4", 100).await.is_err());
        }
    }

    fn fake_adapter() -> ExternalYoutube {
        let path = std::env::current_exe().unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        let mut hash = Sha256::new();
        use std::io::Read;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buffer).unwrap();
            if n == 0 { break; }
            hash.update(&buffer[..n]);
        }
        ExternalYoutube { cfg: Config::default(), exe: path.clone(), node: path.clone(),
            ffmpeg_dir: path.parent().unwrap().to_owned(), checksum: format!("{:x}", hash.finalize()) }
    }

    #[test]
    fn argv_is_fixed_and_proxy_is_explicit() {
        let mut adapter = fake_adapter();
        adapter.cfg.network.egress = streamforge_core::config::Egress::Proxy;
        adapter.cfg.network.http_proxy = Some("http://127.0.0.1:10808".into());
        let scratch = Scratch::new(&std::env::temp_dir()).unwrap();
        let cmd = adapter.base_command(ID, &scratch).unwrap();
        let args: Vec<_> = cmd.as_std().get_args().map(|s| s.to_string_lossy().into_owned()).collect();
        for required in ["--ignore-config", "--no-plugin-dirs","--no-remote-components","--no-js-runtimes",
                         "--no-cache-dir","--no-mark-watched","--no-playlist","--no-check-formats"] {
            assert!(args.iter().any(|a| a == required));
        }
        assert!(args.windows(2).any(|w| w == ["--proxy","http://127.0.0.1:10808/"]));
        assert!(!args.iter().any(|a| a.contains("cookies") || a.contains("po_token") || a == "--allow-unplayable-formats"));
    }

    #[cfg(windows)]
    #[test]
    fn child_runtime_temp_is_conventional_and_uses_same_private_directory() {
        let parent = Scratch::new(&std::env::temp_dir()).unwrap();
        let data = std::fs::canonicalize(&parent.out).unwrap();
        let job = Scratch::new(&data).unwrap();
        let cmd = fake_adapter().base_command(ID, &job).unwrap();
        let envs: std::collections::BTreeMap<_, _> = cmd.as_std().get_envs().collect();
        for key in ["TEMP", "TMP", "TMPDIR"] {
            let actual = envs[OsStr::new(key)].unwrap();
            let plain = Path::new(actual);
            assert!(!actual.to_string_lossy().starts_with(r"\\?\"));
            assert_eq!(std::fs::canonicalize(plain).unwrap(),
                       std::fs::canonicalize(&job.runtime).unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn child_runtime_temp_rejects_non_dos_paths() {
        assert_eq!(
            windows_runtime_candidate(Path::new(r"\\?\C:\Temp\streamforge\runtime")),
            Some(PathBuf::from(r"C:\Temp\streamforge\runtime")),
        );
        for blocked in [
            r"\\?\UNC\server\share\runtime", r"\\.\C:\Temp\runtime",
            r"C:relative\runtime", r"C:\", r"\\?\C:\Temp.\runtime",
            r"\\?\C:\Temp\..\runtime", r"\\?\C:\Temp\COM¹.tmp",
        ] {
            assert!(windows_runtime_candidate(Path::new(blocked)).is_none(), "{blocked}");
        }
        let long = format!(r"C:\{}\runtime", "a".repeat(250));
        assert!(windows_runtime_candidate(Path::new(&long)).is_none());
    }

    // Local synthetic subprocess only; no external binary or network is needed.
    #[test]
    fn fake_child_entry() {
        let Ok(mode) = std::env::var("SF_FIXTURE_MODE") else { return; };
        let dir = PathBuf::from(std::env::var_os("SF_FIXTURE_DIR").unwrap());
        if mode == "grandchild" {
            std::fs::write(dir.join("grandchild-ready"), b"ready").unwrap();
            std::thread::sleep(Duration::from_secs(2));
            std::fs::write(dir.join("grandchild-survived"), b"bad").unwrap();
            std::fs::write(dir.parent().unwrap().join("output").join("late.mp4"), b"bad").unwrap();
        } else if mode == "sleep" || mode == "orphan" {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "external_youtube::tests::fake_child_entry", "--nocapture"])
                .env("SF_FIXTURE_MODE","grandchild");
            // Close all inherited pipes, but remain in the private job/group.
            // A successful parent exit alone must not permit a late writer.
            if mode == "orphan" {
                command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            }
            let mut child = command.spawn().unwrap();
            if mode == "orphan" {
                let deadline = std::time::Instant::now() + Duration::from_secs(8);
                while !dir.join("grandchild-ready").exists() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(20));
                }
                // std Child drop does not kill its still-running subprocess.
                drop(child);
            } else {
                let _ = child.wait();
            }
        } else if mode == "overflow" {
            println!("{}", "x".repeat(32_768));
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn successful_main_exit_quiesces_late_writer_with_closed_pipes() {
        let adapter = fake_adapter();
        let scratch = Scratch::new(&std::env::temp_dir()).unwrap();
        let mut cmd = Command::new(&adapter.exe);
        cmd.args(["--exact", "external_youtube::tests::fake_child_entry", "--nocapture"])
            .env("SF_FIXTURE_MODE", "orphan").env("SF_FIXTURE_DIR", &scratch.home)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let token = CancellationToken::new();
        adapter.run(cmd, &scratch, 0, 4096, Duration::from_secs(15), &token).await.unwrap();
        assert!(scratch.home.join("grandchild-ready").exists());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!scratch.home.join("grandchild-survived").exists());
        assert!(!scratch.out.join("late.mp4").exists());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn fake_child_is_bounded_and_cancel_stops_its_descendants() {
        let adapter = fake_adapter();
        let scratch = Scratch::new(&std::env::temp_dir()).unwrap();
        let fake = |mode: &str| {
            let mut cmd = Command::new(&adapter.exe);
            cmd.args(["--exact", "external_youtube::tests::fake_child_entry", "--nocapture"])
                .env("SF_FIXTURE_MODE", mode).env("SF_FIXTURE_DIR", &scratch.home)
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
            cmd
        };
        let token = CancellationToken::new();
        let error = adapter.run(fake("overflow"), &scratch, 0, 1024, Duration::from_secs(10), &token)
            .await.unwrap_err();
        assert_eq!(error.code, Code::LimitExceeded);

        let child_token = token.clone();
        let ready = scratch.home.join("grandchild-ready");
        let waiter = tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(8), async {
                while !ready.exists() { tokio::time::sleep(Duration::from_millis(20)).await; }
            }).await;
            child_token.cancel();
            result
        });
        let error = adapter.run(fake("sleep"), &scratch, 0, 4096, Duration::from_secs(15), &token)
            .await.unwrap_err();
        waiter.await.unwrap().unwrap();
        assert_eq!(error.code, Code::Cancelled);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!scratch.home.join("grandchild-survived").exists());
    }
}
