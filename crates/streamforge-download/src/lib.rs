#![forbid(unsafe_code)]

mod manifest;

use futures_util::{StreamExt, stream::FuturesUnordered};
use manifest::{Hls, Part, Range, Track};
use reqwest::{
    Response, StatusCode,
    header::{
        CONTENT_ENCODING, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, IF_RANGE,
        RANGE,
    },
};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use streamforge_core::{
    Code, Error, Result,
    config::Limits,
    fs::{ensure_dir, remove_dir, remove_file, safe_dir_exists, safe_file},
    http::{Http, Scope},
    model::{Protocol, known_ext, now_ms},
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
};
use tokio_util::sync::CancellationToken;
use url::Url;

#[derive(Default)]
pub struct Meter {
    bytes: AtomicU64,
}

impl Meter {
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
    fn add(&self, n: u64) {
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }
    fn subtract(&self, n: u64) {
        self.bytes.fetch_sub(n, Ordering::Relaxed);
    }
    fn reset_to(&self, n: u64) {
        self.bytes.store(n, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct Downloader {
    http: Http,
    limits: Limits,
    connections: Arc<Semaphore>,
}

pub struct Download<'a> {
    pub url: Url,
    pub scope: Scope,
    pub protocol: Protocol,
    pub ext_hint: Option<&'a str>,
    pub directory: &'a Path,
    pub audio_only: bool,
    pub max_bytes: u64,
}

pub struct LocalTrack {
    pub path: PathBuf,
    pub ext: &'static str,
    pub bytes: u64,
}

struct Budget<'a> {
    max: u64,
    consumed: AtomicU64,
    meter: &'a Meter,
}
impl<'a> Budget<'a> {
    fn new(max: u64, meter: &'a Meter) -> Self {
        Self {
            max,
            consumed: AtomicU64::new(0),
            meter,
        }
    }
    fn add(&self, n: u64) -> Result<()> {
        let mut size = self.consumed.load(Ordering::Relaxed);
        loop {
            let sum = size
                .checked_add(n)
                .filter(|sum| *sum <= self.max)
                .ok_or_else(|| {
                    Error::limit("The downloaded media exceeds the configured size limit")
                })?;
            match self.consumed.compare_exchange_weak(
                size,
                sum,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => size = actual,
            }
        }
        self.meter.add(n);
        Ok(())
    }
}

struct Charge<'a> {
    budget: &'a Budget<'a>,
    bytes: u64,
    keep: bool,
}
impl Charge<'_> {
    fn add(&mut self, n: u64) -> Result<()> {
        self.budget.add(n)?;
        self.bytes += n;
        Ok(())
    }
}
impl Drop for Charge<'_> {
    fn drop(&mut self) {
        if !self.keep {
            self.budget
                .consumed
                .fetch_sub(self.bytes, Ordering::Relaxed);
            self.budget.meter.subtract(self.bytes);
        }
    }
}

#[derive(Clone)]
struct Identity {
    url: Url,
    etag: HeaderValue,
    total: u64,
}

struct Transfer<'a> {
    scope: Scope,
    token: &'a CancellationToken,
    meter: &'a Meter,
    max_bytes: u64,
}

struct Parts<'a> {
    tracks: &'a [Part],
    dir: &'a Path,
    output: &'a Path,
    identity: Option<&'a Identity>,
}

impl Downloader {
    pub fn new(http: Http, limits: Limits) -> Self {
        Self {
            http,
            connections: Arc::new(Semaphore::new(limits.concurrent_transfers)),
            limits,
        }
    }

    pub async fn download(
        &self,
        req: Download<'_>,
        meter: &Meter,
        token: &CancellationToken,
    ) -> Result<Vec<LocalTrack>> {
        let max_bytes = req.max_bytes.min(self.limits.max_artifact_bytes);
        if max_bytes == 0 {
            return Err(Error::limit("No media budget remains for this track"));
        }
        ensure_dir(req.directory).await?;
        let transfer = Transfer {
            scope: req.scope,
            token,
            meter,
            max_bytes,
        };
        let before = meter.bytes();
        let result = match req.protocol {
            Protocol::Http => {
                let ext = req.ext_hint.and_then(known_ext).unwrap_or("bin");
                self.http_file(req.url, req.directory, ext, &transfer)
                    .await
                    .map(|track| vec![track])
            }
            Protocol::Hls | Protocol::Dash => {
                self.manifest_file(
                    req.url,
                    req.protocol,
                    req.directory,
                    req.audio_only,
                    &transfer,
                )
                .await
            }
        };
        if result.is_err() {
            meter.reset_to(before);
        }
        result
    }

    async fn manifest_file(
        &self,
        url: Url,
        kind: Protocol,
        directory: &Path,
        audio_only: bool,
        ctx: &Transfer<'_>,
    ) -> Result<Vec<LocalTrack>> {
        let (base, text) = self.manifest_text(url, ctx).await?;
        let plans = match kind {
            Protocol::Hls => {
                match manifest::hls(&text, &base, self.limits.max_segments, audio_only)? {
                    Hls::Media(plan) => vec![plan],
                    Hls::Master { video, audio } => {
                        let mut plans = Vec::new();
                        let mut left = self.limits.max_segments;
                        for url in video.into_iter().chain(audio) {
                            let (base, text) = self.manifest_text(url, ctx).await?;
                            let Hls::Media(plan) = manifest::hls(&text, &base, left, audio_only)?
                            else {
                                return Err(Error::unsupported(
                                    "Nested HLS master playlists are not supported",
                                ));
                            };
                            left -= plan.parts.len();
                            plans.push(plan);
                        }
                        plans
                    }
                }
            }
            Protocol::Dash => manifest::dash(&text, &base, self.limits.max_segments, audio_only)?,
            Protocol::Http => return Err(Error::internal()),
        };
        for part in plans.iter().flat_map(|plan| &plan.parts) {
            self.http.validate_url(&part.url, ctx.scope)?;
        }
        let mut result = Vec::new();
        let mut remaining = ctx.max_bytes;
        for (i, Track { parts, ext }) in plans.into_iter().enumerate() {
            if remaining == 0 {
                return Err(Error::limit("The manifest tracks exceed the configured size limit"));
            }
            let track_ctx = Transfer { max_bytes: remaining, ..*ctx };
            let path = directory.join(format!("manifest-{i}.{ext}"));
            let segments = directory.join(format!("segments-{i}"));
            remove_dir(&segments).await?;
            ensure_dir(&segments).await?;
            let size = self
                .parts(
                    Parts {
                        tracks: &parts,
                        dir: &segments,
                        output: &path,
                        identity: None,
                    },
                    &track_ctx,
                )
                .await?;
            remaining = remaining.checked_sub(size).ok_or_else(|| {
                Error::limit("The manifest tracks exceed the configured size limit")
            })?;
            remove_dir(&segments).await?;
            result.push(LocalTrack {
                path,
                ext,
                bytes: size,
            });
        }
        if result.is_empty() {
            return Err(Error::unsupported("Manifest has no usable tracks"));
        }
        Ok(result)
    }

    async fn manifest_text(&self, url: Url, ctx: &Transfer<'_>) -> Result<(Url, String)> {
        let (canonical, bytes) = self
            .http
            .get_bytes(url, ctx.scope, self.limits.max_manifest_bytes, ctx.token)
            .await?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::new(Code::UpstreamRejected, "Manifest is not UTF-8"))?;
        Ok((canonical, text))
    }

    async fn http_file(
        &self,
        url: Url,
        directory: &Path,
        ext: &'static str,
        ctx: &Transfer<'_>,
    ) -> Result<LocalTrack> {
        let output = directory.join(format!("stream.{ext}"));
        let stage = directory.join("ranges");
        let probe_range = Range { start: 0, end: 0 };
        let probe = self
            .http
            .get(
                url.clone(),
                ctx.scope,
                range_headers(probe_range, None)?,
                ctx.token,
            )
            .await?;
        if probe.status().is_success() {
            check_media_type(&probe, ctx.scope)?;
        }
        let identity = if probe.status() == StatusCode::PARTIAL_CONTENT {
            let (range, total) = content_range(&probe)?;
            if range != probe_range {
                return Err(changed());
            }
            if total > ctx.max_bytes {
                return Err(Error::limit("Media exceeds configured file size"));
            }
            strong_etag(&probe).map(|etag| Identity {
                url: probe.url().clone(),
                etag,
                total,
            })
        } else if probe.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            None
        } else {
            Http::require_status(&probe, ctx.scope)?;
            None
        };
        drop(probe);

        if let Some(identity) = identity {
            let chunk = self
                .limits
                .range_chunk_bytes
                .max(identity.total.div_ceil(self.limits.max_segments as u64));
            let parts = (0..identity.total.div_ceil(chunk))
                .map(|i| {
                    let start = i * chunk;
                    let end = (start + chunk).min(identity.total) - 1;
                    Part {
                        url: identity.url.clone(),
                        range: Some(Range { start, end }),
                    }
                })
                .collect::<Vec<_>>();
            prepare_range_dir(&stage, &identity, chunk).await?;
            let before = ctx.meter.bytes();
            match self
                .parts(
                    Parts {
                        tracks: &parts,
                        dir: &stage,
                        output: &output,
                        identity: Some(&identity),
                    },
                    ctx,
                )
                .await
            {
                Ok(bytes) => {
                    remove_dir(&stage).await?;
                    return Ok(LocalTrack {
                        path: output,
                        ext,
                        bytes,
                    });
                }
                Err(e) if e.code == Code::ResourceChanged => {
                    ctx.meter.reset_to(before);
                    remove_dir(&stage).await?;
                }
                Err(e) => return Err(e),
            }
        } else {
            remove_dir(&stage).await?;
        }
        // A server without a strong identity is still usable, but its bytes are never mixed
        // with earlier responses. Retry the full request, not the partially written file.
        let budget = Budget::new(ctx.max_bytes, ctx.meter);
        let part = Part { url, range: None };
        let bytes = self.fetch_retry(&part, &output, None, &budget, ctx).await?;
        Ok(LocalTrack {
            path: output,
            ext,
            bytes,
        })
    }

    async fn parts(&self, p: Parts<'_>, ctx: &Transfer<'_>) -> Result<u64> {
        if p.tracks.is_empty() {
            return Err(Error::unsupported("Empty media track"));
        }
        let budget = Budget::new(ctx.max_bytes, ctx.meter);
        let file_at = |i: usize| p.dir.join(format!("{i:06}.part"));
        let mut active = FuturesUnordered::new();
        let mut pending = p.tracks.iter().enumerate();
        let mut size = 0u64;
        loop {
            while active.len() < self.limits.segment_parallelism {
                let Some((i, part)) = pending.next() else {
                    break;
                };
                active.push(self.cached_fetch(part, file_at(i), p.identity, &budget, ctx));
            }
            match active.next().await {
                Some(result) => size += result?,
                None => break,
            }
        }
        remove_file(p.output).await?;
        let mut assembled = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(p.output)
            .await?;
        let mut total = 0u64;
        let mut buffer = vec![0u8; 128 * 1024];
        for i in 0..p.tracks.len() {
            let part = file_at(i);
            safe_file(&part).await?.ok_or_else(Error::internal)?;
            let mut input = fs::File::open(part).await?;
            loop {
                let n = tokio::select! {
                    biased;
                    () = ctx.token.cancelled() => return Err(Error::cancelled()),
                    result = input.read(&mut buffer) => result?,
                };
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > size {
                    return Err(changed());
                }
                assembled.write_all(&buffer[..n]).await?;
            }
        }
        if total != size {
            return Err(changed());
        }
        assembled.sync_data().await?;
        Ok(size)
    }

    async fn cached_fetch(
        &self,
        part: &Part,
        path: PathBuf,
        identity: Option<&Identity>,
        budget: &Budget<'_>,
        ctx: &Transfer<'_>,
    ) -> Result<u64> {
        if identity.is_some()
            && let Some(meta) = safe_file(&path).await?
            && part.range.is_some_and(|r| r.bytes() == meta.len())
        {
            budget.add(meta.len())?;
            return Ok(meta.len());
        }
        self.fetch_retry(part, &path, identity, budget, ctx).await
    }

    async fn fetch_retry(
        &self,
        part: &Part,
        output: &Path,
        identity: Option<&Identity>,
        budget: &Budget<'_>,
        ctx: &Transfer<'_>,
    ) -> Result<u64> {
        for attempt in 0..=self.limits.transfer_retries {
            match self.fetch(part, output, identity, budget, ctx).await {
                Err(error)
                    if error.retryable
                        && error.code != Code::LinksExpired
                        && attempt < self.limits.transfer_retries =>
                {
                    let wait = error.retry_delay(Duration::from_millis(
                        (200u64 << attempt).min(10_000) + (now_ms() as u64 % 151),
                    ));
                    tokio::select! {
                        biased;
                        () = ctx.token.cancelled() => return Err(Error::cancelled()),
                        () = tokio::time::sleep(wait) => {}
                    }
                }
                result => return result,
            }
        }
        Err(Error::internal())
    }

    async fn fetch(
        &self,
        part: &Part,
        output: &Path,
        identity: Option<&Identity>,
        budget: &Budget<'_>,
        ctx: &Transfer<'_>,
    ) -> Result<u64> {
        let _slot = tokio::select! {
            biased;
            () = ctx.token.cancelled() => return Err(Error::cancelled()),
            permit = self.connections.acquire() => permit.map_err(|_| Error::internal())?,
        };
        let headers = if let Some(range) = part.range {
            range_headers(range, identity)?
        } else {
            HeaderMap::new()
        };
        let mut response = self
            .http
            .get(part.url.clone(), ctx.scope, headers, ctx.token)
            .await?;
        Http::require_status(&response, ctx.scope).map_err(|e| {
            if e.code == Code::UpstreamRejected
                && identity.is_some()
                && response.status() == StatusCode::RANGE_NOT_SATISFIABLE
            {
                changed()
            } else {
                e
            }
        })?;
        check_media_type(&response, ctx.scope)?;
        let expected = validate_response(&response, part.range, identity)?;
        if expected.is_some_and(|n| n > budget.max) {
            return Err(Error::limit("Media part exceeds the size limit"));
        }

        let temp = output.with_extension(format!(
            "{}.partial",
            output.extension().and_then(|e| e.to_str()).unwrap_or("bin")
        ));
        remove_file(&temp).await?;
        let mut charge = Charge {
            budget,
            bytes: 0,
            keep: false,
        };
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .await?;
        let outcome = async {
            loop {
                let chunk = tokio::select! {
                    biased;
                    () = ctx.token.cancelled() => return Err(Error::cancelled()),
                    chunk = response.chunk() => chunk.map_err(Error::from_http)?,
                };
                let Some(chunk) = chunk else {
                    break;
                };
                let size = chunk.len() as u64;
                if expected.is_some_and(|n| size > n.saturating_sub(charge.bytes)) {
                    return Err(changed());
                }
                charge.add(size)?;
                file.write_all(&chunk).await?;
            }
            if charge.bytes == 0 || expected.is_some_and(|n| n != charge.bytes) {
                return Err(Error::new(
                    Code::UpstreamUnavailable,
                    "Upstream sent empty or incomplete data",
                ));
            }
            file.sync_data().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(e) = outcome {
            remove_file(&temp).await?;
            return Err(e);
        }
        remove_file(output).await?;
        fs::rename(&temp, output).await?;
        charge.keep = true;
        Ok(charge.bytes)
    }
}

fn check_media_type(response: &Response, scope: Scope) -> Result<()> {
    if scope == Scope::YoutubeMedia
        && response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .is_some_and(|s| {
                ["text/html", "application/xhtml+xml", "application/json"]
                    .iter()
                    .any(|mime| s.trim().eq_ignore_ascii_case(mime))
            })
    {
        return Err(Error::new(
            Code::UpstreamRejected,
            "YouTube media address returned an HTML or JSON response instead of bytes",
        ));
    }
    Ok(())
}

fn changed() -> Error {
    Error::new(
        Code::ResourceChanged,
        "Upstream byte range or representation changed",
    )
}

fn range_headers(range: Range, identity: Option<&Identity>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(&format!("bytes={}-{}", range.start, range.end))
        .map_err(|_| Error::internal())?;
    headers.insert(RANGE, value);
    if let Some(identity) = identity {
        headers.insert(IF_RANGE, identity.etag.clone());
    }
    Ok(headers)
}

fn strong_etag(response: &Response) -> Option<HeaderValue> {
    let header = response.headers().get(ETAG)?;
    let raw = header.to_str().ok()?;
    (raw.len() <= 512 && raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2)
        .then(|| header.clone())
}

fn content_range(response: &Response) -> Result<(Range, u64)> {
    let value = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(changed)?;
    parse_content_range(value).ok_or_else(changed)
}

fn parse_content_range(value: &str) -> Option<(Range, u64)> {
    let (interval, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = interval.split_once('-')?;
    let total = total.parse::<u64>().ok()?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    (start <= end && end < total).then_some((Range { start, end }, total))
}

fn validate_response(
    response: &Response,
    range: Option<Range>,
    identity: Option<&Identity>,
) -> Result<Option<u64>> {
    if response
        .headers()
        .get(CONTENT_ENCODING)
        .is_some_and(|e| e != "identity")
    {
        return Err(Error::unsupported(
            "Compressed media transport is not supported",
        ));
    }
    if let Some(range) = range {
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(changed());
        }
        let (actual, total) = content_range(response)?;
        if actual != range
            || response
                .content_length()
                .is_some_and(|n| n != range.bytes())
        {
            return Err(changed());
        }
        if let Some(identity) = identity
            && (response.url() != &identity.url
                || total != identity.total
                || strong_etag(response).as_ref() != Some(&identity.etag))
        {
            return Err(changed());
        }
        Ok(Some(range.bytes()))
    } else {
        if response.status() != StatusCode::OK {
            return Err(changed());
        }
        Ok(response.content_length())
    }
}

async fn prepare_range_dir(path: &Path, identity: &Identity, chunk: u64) -> Result<()> {
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(format!(
            "{}\n{}\n{}\n{}\n",
            identity.url,
            identity.etag.to_str().map_err(|_| Error::internal())?,
            identity.total,
            chunk
        ))
    );
    let checkpoint = path.join("identity");
    if safe_dir_exists(path).await? {
        let matches = if let Some(meta) = safe_file(&checkpoint).await? {
            meta.len() == 64 && fs::read_to_string(&checkpoint).await? == fingerprint
        } else {
            false
        };
        if !matches {
            remove_dir(path).await?;
        }
    }
    ensure_dir(path).await?;
    if safe_file(&checkpoint).await?.is_none() {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&checkpoint)
            .await?;
        f.write_all(fingerprint.as_bytes()).await?;
        f.sync_data().await?;
    }
    let mut entries = fs::read_dir(path).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.path().extension().is_some_and(|ext| ext == "partial") {
            remove_file(&entry.path()).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_content_ranges() {
        assert_eq!(
            parse_content_range("bytes 5-7/8"),
            Some((Range { start: 5, end: 7 }, 8))
        );
        for value in [
            "bytes 7-5/8",
            "bytes 5-8/8",
            "bytes 0-1/*",
            "bytes 0-1/0",
            "junk",
        ] {
            assert!(parse_content_range(value).is_none());
        }
    }
}
