#![deny(unsafe_code)]

// The only unsafe code is the audited platform process-family owner.
#[allow(unsafe_code)]
mod child_tree;
mod external_youtube;
mod store;
#[cfg(test)]
mod youtube_tests;

use reqwest::header::HeaderMap;
use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use store::{Store, Work};
use streamforge_core::{
    Code, Error, Result, Stage,
    config::Config,
    fs::{ensure_dir, remove_dir, remove_file, safe_dir_exists, safe_file},
    http::{Http, Scope, parse_url, youtube_input_host},
    model::{
        Artifact, Format, Job, JobRequest, MediaInfo, Output, Progress, Protocol, State,
        media_content_type, now_ms,
    },
};
use streamforge_download::{Download, Downloader, LocalTrack, Meter};
use streamforge_extractors::{Asset, Extracted, Registry, Stream, select_external_youtube, youtube_video_id};
use external_youtube::ExternalYoutube;
use streamforge_media::{Convert, ProcessingProgress, Processor, Verify};
use tokio::{
    fs,
    io::{AsyncRead, AsyncWriteExt, ReadBuf},
    sync::{Mutex as AsyncMutex, Notify, Semaphore},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const FINALIZATION_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

pub struct Engine {
    cfg: Config,
    root: PathBuf,
    store: Store,
    http: Http,
    extractors: Registry,
    external_youtube: Option<ExternalYoutube>,
    downloader: Downloader,
    media: Processor,
    jobs: Mutex<HashMap<Uuid, Arc<Flight>>>,
    stalled_finalizations: AtomicUsize,
    readers: Arc<Mutex<HashMap<Uuid, usize>>>,
    file_gate: AsyncMutex<()>,
    extract_slots: Semaphore,
    media_slots: Semaphore,
    notify: Notify,
    stop: CancellationToken,
    _lock: File,
}

struct Flight {
    token: CancellationToken,
    phase: AtomicU8,
    meter: Meter,
    external_bytes: AtomicU64,
    total: AtomicU64,
    processing: ProcessingProgress,
}

impl Flight {
    fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            phase: AtomicU8::new(0),
            meter: Meter::default(),
            external_bytes: AtomicU64::new(0),
            total: AtomicU64::new(0),
            processing: ProcessingProgress::default(),
        }
    }

    fn snapshot(&self) -> Progress {
        let phase_id = self.phase.load(Ordering::Relaxed);
        let phase = match phase_id {
            1 => "downloading",
            2 => "processing",
            3 => "publishing",
            4 => "refreshing_links",
            5 => "verifying_media",
            6 => "finalizing",
            _ => "extracting",
        };
        let downloaded_bytes = self.meter.bytes().saturating_add(self.external_bytes.load(Ordering::Relaxed));
        let total = self.total.load(Ordering::Relaxed);
        Progress {
            phase: phase.into(),
            downloaded_bytes,
            total_bytes: (total > 0 && total >= downloaded_bytes).then_some(total),
            processing_percent: (phase_id == 2).then(|| self.processing.percent()),
        }
    }
}

// The count covers only workers that have seen a terminal-write failure.
struct StalledFinalization<'a>(&'a AtomicUsize);

impl<'a> StalledFinalization<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count)
    }
}

impl Drop for StalledFinalization<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct Workers {
    stop: CancellationToken,
    handles: Vec<JoinHandle<()>>,
}

impl Workers {
    pub async fn shutdown(mut self) {
        self.stop.cancel();
        for handle in self.handles.drain(..) {
            if handle.await.is_err() {
                tracing::error!("A StreamForge background task stopped unexpectedly");
            }
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub struct ArtifactReader {
    pub info: Artifact,
    pub file: LeasedFile,
}

pub struct LeasedFile {
    pub file: fs::File,
    id: Uuid,
    readers: Arc<Mutex<HashMap<Uuid, usize>>>,
}

impl AsyncRead for LeasedFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        ctx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.file).poll_read(ctx, buf)
    }
}

impl Drop for LeasedFile {
    fn drop(&mut self) {
        if let Ok(mut readers) = self.readers.lock()
            && let Some(n) = readers.get_mut(&self.id)
        {
            *n = n.saturating_sub(1);
            if *n == 0 {
                readers.remove(&self.id);
            }
        }
    }
}

impl Engine {
    pub async fn open(cfg: Config, stop: CancellationToken) -> Result<Arc<Self>> {
        let http = Http::new(cfg.network.clone())?;
        Self::open_with_http(cfg, stop, http).await
    }

    async fn open_with_http(mut cfg: Config, stop: CancellationToken, http: Http) -> Result<Arc<Self>> {
        cfg.apply_backend_limits();
        cfg.validate()?;
        let external_youtube = ExternalYoutube::from_config(&cfg).await?;
        let root = initialize_root(&cfg.data_dir).await?;
        let lock_path = root.join("engine.lock");
        safe_file(&lock_path).await?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        // Use the portable fs2 lock explicitly, even on Rust versions with std file locks.
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| {
            Error::new(
                Code::Conflict,
                "Another process owns this StreamForge data directory",
            )
        })?;
        for name in [
            "queue.sqlite3",
            "queue.sqlite3-wal",
            "queue.sqlite3-shm",
            "queue.sqlite3-journal",
        ] {
            safe_file(&root.join(name)).await?;
        }
        let jobs = root.join("jobs");
        ensure_dir(&jobs).await?;
        let store = Store::open(&root.join("queue.sqlite3"), cfg.limits.clone()).await?;
        store.recover().await?;
        let extractors = Registry::new(http.clone(), cfg.limits.max_metadata_bytes);
        let downloader = Downloader::new(http.clone(), cfg.limits.clone());
        let media = Processor::new(cfg.media.clone());
        let engine = Arc::new(Self {
            root: jobs,
            store,
            http,
            extractors,
            external_youtube,
            downloader,
            media,
            jobs: Mutex::new(HashMap::new()),
            stalled_finalizations: AtomicUsize::new(0),
            readers: Arc::new(Mutex::new(HashMap::new())),
            file_gate: AsyncMutex::new(()),
            extract_slots: Semaphore::new(cfg.limits.max_extractors),
            media_slots: Semaphore::new(cfg.limits.workers.min(2)),
            notify: Notify::new(),
            cfg,
            stop,
            _lock: lock,
        });
        engine.cleanup().await?;
        Ok(engine)
    }

    pub fn spawn(self: &Arc<Self>) -> Workers {
        let mut handles = Vec::new();
        for _ in 0..self.cfg.limits.workers {
            let engine = self.clone();
            handles.push(tokio::spawn(async move { engine.worker().await }));
        }
        let engine = self.clone();
        handles.push(tokio::spawn(async move { engine.janitor().await }));
        let engine = self.clone();
        handles.push(tokio::spawn(async move { engine.webhooks().await }));
        Workers {
            stop: self.stop.clone(),
            handles,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub async fn ready(&self) -> bool {
        let available = || {
            !self.stop.is_cancelled() && self.stalled_finalizations.load(Ordering::Acquire) == 0
        };
        available() && self.store.healthy().await && available()
    }

    pub fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }

    pub async fn extract(&self, url: &str) -> Result<MediaInfo> {
        let _slot = self
            .extract_slots
            .try_acquire()
            .map_err(|_| Error::new(Code::RateLimited, "Extractor capacity is busy"))?;
        let token = self.stop.child_token();
        if let Some(external) = self.external_for(url)? {
            return external.extract(url, &token).await;
        }
        let deadline = Duration::from_secs(self.cfg.limits.job_timeout_seconds.min(60));
        let result = tokio::time::timeout(deadline, self.extractors.extract(url, &token)).await;
        result
            .map_err(|_| Error::new(Code::Timeout, "Extraction timed out"))?
            .map(|e| e.info)
    }

    fn external_for(&self, url: &str) -> Result<Option<&ExternalYoutube>> {
        let parsed = parse_url(url)?;
        Ok(self.external_youtube.as_ref().filter(|_| youtube_input_host(&parsed)))
    }

    /// Check the pinned backend without opening the configured database.
    pub async fn check_external_backend(cfg: &Config) -> Result<bool> {
        Ok(ExternalYoutube::from_config(cfg).await?.is_some())
    }

    /// Metadata-only doctor uses the same adapter as the queue and API.
    pub async fn diagnose_external(
        cfg: &Config, url: &str, token: &CancellationToken,
    ) -> Result<Option<MediaInfo>> {
        match ExternalYoutube::from_config(cfg).await? {
            Some(external) => external.extract(url, token).await.map(Some),
            None => Ok(None),
        }
    }

    pub async fn enqueue(
        &self,
        tenant: &str,
        request: &JobRequest,
        key: Option<&str>,
    ) -> Result<(Job, bool)> {
        if self.stop.is_cancelled() {
            return Err(Error::new(
                Code::UpstreamUnavailable,
                "Service is shutting down",
            ));
        }
        request.validate()?;
        self.extractors.validate_source(&request.url)?;
        if self.external_for(&request.url)?.is_some() && (!request.caption_ids.is_empty() || request.include_thumbnail) {
            return Err(Error::unsupported("External YouTube backend does not yet support captions or thumbnails"));
        }
        let result = self.store.put(tenant, request, key).await?;
        if result.1 {
            self.notify.notify_waiters();
        }
        Ok(result)
    }

    pub async fn get(&self, tenant: &str, id: Uuid) -> Result<Job> {
        let mut job = self.store.get(tenant, id).await?;
        self.add_live_progress(&mut job)?;
        Ok(job)
    }

    pub async fn list(&self, tenant: &str, limit: u32, offset: u32) -> Result<Vec<Job>> {
        if !(1..=100).contains(&limit) || offset > 500_000 {
            return Err(Error::invalid("Invalid pagination bounds"));
        }
        let mut jobs = self.store.list(tenant, limit, offset).await?;
        for job in &mut jobs {
            self.add_live_progress(job)?;
        }
        Ok(jobs)
    }

    fn add_live_progress(&self, job: &mut Job) -> Result<()> {
        if job.state == State::Running
            && let Some(flight) = self
                .jobs
                .lock()
                .map_err(|_| Error::internal())?
                .get(&job.id)
        {
            job.progress = flight.snapshot();
        }
        Ok(())
    }

    pub async fn cancel(&self, tenant: &str, id: Uuid) -> Result<Job> {
        let result = self.store.cancel(tenant, id).await?;
        if let Some(flight) = self.jobs.lock().map_err(|_| Error::internal())?.get(&id) {
            flight.token.cancel();
        }
        Ok(result)
    }

    pub async fn file(&self, tenant: &str, id: Uuid, artifact: &str) -> Result<ArtifactReader> {
        if !valid_file_name(artifact) {
            return Err(Error::new(Code::NotFound, "Artifact not found"));
        }
        let _gate = self.file_gate.lock().await;
        let job = self.store.get(tenant, id).await?;
        let not_found = || Error::new(Code::NotFound, "Artifact not found");
        if job.state != State::Completed || job.expires_at_ms.is_some_and(|x| x <= now_ms()) {
            return Err(not_found());
        }
        let info = job
            .artifacts
            .into_iter()
            .find(|f| f.id == artifact && valid_file_name(&f.name))
            .ok_or_else(not_found)?;
        let root = self.root.join(id.to_string());
        let published = root.join("published");
        if !safe_dir_exists(&root).await? || !safe_dir_exists(&published).await? {
            return Err(not_found());
        }
        let path = published.join(&info.name);
        let meta = safe_file(&path).await?.ok_or_else(not_found)?;
        if meta.len() != info.bytes {
            return Err(Error::new(Code::Storage, "Stored artifact size changed"));
        }
        let file = fs::File::open(path).await?;
        *self
            .readers
            .lock()
            .map_err(|_| Error::internal())?
            .entry(id)
            .or_default() += 1;
        Ok(ArtifactReader {
            info,
            file: LeasedFile {
                file,
                id,
                readers: self.readers.clone(),
            },
        })
    }

    pub async fn metrics(&self) -> Result<String> {
        let (states, reserved) = self.store.metrics().await?;
        let mut output = String::from(
            "# HELP streamforge_jobs Retained jobs by state\n# TYPE streamforge_jobs gauge\n",
        );
        for state in [
            State::Queued,
            State::Running,
            State::Completed,
            State::Failed,
            State::Cancelled,
            State::Expired,
        ] {
            let count = states
                .iter()
                .find(|(name, _)| name == state.as_str())
                .map_or(0, |(_, count)| *count);
            output.push_str(&format!(
                "streamforge_jobs{{state=\"{}\"}} {count}\n",
                state.as_str()
            ));
        }
        output.push_str("# HELP streamforge_disk_reserved_bytes Storage bytes committed to active and retained jobs\n# TYPE streamforge_disk_reserved_bytes gauge\n");
        output.push_str(&format!("streamforge_disk_reserved_bytes {reserved}\n"));
        Ok(output)
    }

    async fn worker(self: Arc<Self>) {
        loop {
            if self.stop.is_cancelled() {
                break;
            }
            match self.store.claim().await {
                Ok(Some(work)) => self.run(work).await,
                Ok(None) => {
                    tokio::select! {
                        () = self.stop.cancelled() => break,
                        () = self.notify.notified() => {},
                        () = tokio::time::sleep(Duration::from_millis(450)) => {},
                    }
                }
                Err(err) => {
                    tracing::error!(code = ?err.code, "Cannot claim a queued job");
                    tokio::select! {
                        () = self.stop.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(2)) => {},
                    }
                }
            }
        }
    }

    async fn run(&self, work: Work) {
        let id = work.job.id;
        let flight = Arc::new(Flight::new());
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.insert(id, flight.clone());
        }
        let initial_cancel = self
            .store
            .checkpoint(id, &flight.snapshot())
            .await
            .unwrap_or(false);
        if initial_cancel || self.stop.is_cancelled() {
            flight.token.cancel();
        }
        tracing::info!(%id, attempt = work.job.attempts, "Executing job");
        let mut tick = tokio::time::interval(Duration::from_millis(800));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let deadline = tokio::time::sleep(Duration::from_secs(self.cfg.limits.job_timeout_seconds));
        tokio::pin!(deadline);
        let mut timed_out = false;
        let mut stopped = self.stop.is_cancelled();
        let mut outcome = {
            let operation = self.execute(&work, &flight);
            tokio::pin!(operation);
            loop {
                tokio::select! {
                    biased;
                    () = self.stop.cancelled(), if !stopped => { stopped = true; flight.token.cancel(); }
                    () = &mut deadline, if !timed_out && !stopped => { timed_out = true; flight.token.cancel(); }
                    result = &mut operation => break result,
                    _ = tick.tick() => {
                        if self.store.checkpoint(id, &flight.snapshot()).await.unwrap_or(false) {
                            flight.token.cancel();
                        }
                    }
                }
            }
        };
        if timed_out && outcome.is_err() {
            outcome = Err(Error::new(Code::Timeout, "Job deadline exceeded"));
        }
        let mut requeued = false;
        if let Err(error) = &outcome {
            let retry = error.retryable && work.job.attempts < self.cfg.limits.max_job_attempts;
            if stopped || retry {
                let delay = if stopped {
                    0
                } else {
                    let base =
                        Duration::from_millis((1_000_u64 << (work.job.attempts - 1)).min(30_000));
                    error.retry_delay(base).as_millis() as i64
                };
                requeued = self
                    .store
                    .retry(id, (!stopped).then_some(error), delay)
                    .await
                    .unwrap_or(false);
            }
        }
        if !requeued {
            let snapshot = flight.snapshot();
            flight.phase.store(6, Ordering::Relaxed);
            if let Some(state) = self
                .persist_outcome(id, work.job.attempts, &outcome, &snapshot)
                .await
            {
                tracing::info!(%id, state = state.as_str(), "Job ended");
                if state != State::Completed
                    && let Err(e) = self.clean_one(id).await
                {
                    tracing::warn!(%id, code = ?e.code, "Deferred job file cleanup");
                }
            }
        }
        // A requeued job may already have been reclaimed by another worker.
        if let Ok(mut jobs) = self.jobs.lock()
            && jobs.get(&id).is_some_and(|live| Arc::ptr_eq(live, &flight))
        {
            jobs.remove(&id);
        }
        self.notify.notify_waiters();
    }

    async fn persist_outcome(
        &self,
        id: Uuid,
        attempt: u32,
        outcome: &Result<Vec<Artifact>>,
        snapshot: &Progress,
    ) -> Option<State> {
        let mut stall = None;
        let mut delay = Duration::from_millis(300);
        loop {
            // Keep the worker, flight and published files while SQLite is unavailable.
            // Retry only the terminal transaction, not the download or conversion.
            let write = self.store.finish(id, attempt, outcome, snapshot);
            tokio::pin!(write);
            let result = tokio::select! {
                biased;
                () = self.stop.cancelled() => return finish_on_shutdown(id, write).await,
                result = &mut write => result,
            };
            match result {
                Ok(state) => return state,
                Err(err) if stall.is_none() => {
                    stall = Some(StalledFinalization::new(&self.stalled_finalizations));
                    tracing::warn!(%id, code = ?err.code, "Cannot persist final job state; retrying");
                }
                Err(_) => {}
            }
            tokio::select! {
                biased;
                // Wake immediately and give the next write one shutdown grace period.
                () = self.stop.cancelled() => {},
                () = tokio::time::sleep(delay) => {},
            }
            delay = delay.saturating_mul(2).min(Duration::from_secs(15));
        }
    }

    async fn execute(&self, work: &Work, flight: &Flight) -> Result<Vec<Artifact>> {
        let token = &flight.token;
        if token.is_cancelled() {
            return Err(Error::cancelled());
        }
        let root = self.root.join(work.job.id.to_string());
        ensure_dir(&root).await?;
        let temp = root.join("work");
        let staging = root.join("publishing");
        let published = root.join("published");
        remove_dir(&published).await?;
        remove_dir(&staging).await?;
        ensure_dir(&temp).await?;
        ensure_dir(&staging).await?;
        clean_stale_inputs(&temp).await?;

        let media_limit = work.request.media_limit(self.cfg.limits.max_artifact_bytes);
        let (extracted, selected, inputs) = if let Some(external) = self.external_for(&work.request.url)? {
            self.external_inputs(external, work, flight, &temp, media_limit).await?
        } else {
            let extracted = self.extractors.extract(&work.request.url, token).await?;
            let youtube = extracted.info.platform == "youtube";
            let (selected, quality) = if youtube && !work.job.selected_formats.is_empty() {
                extracted.reselect(&work.job.selected_formats).map(|streams| (streams, None))
            } else {
                extracted.select_for_job(&work.request, media_limit)
            }
            .map_err(|e| e.at(Stage::Selection))?;
            if selected.len() > 1 && selected.iter().any(|s| s.format.protocol != Protocol::Http) {
                return Err(
                    Error::invalid("Choose one manifest or up to two HTTP formats")
                        .at(Stage::Selection),
                );
            }
            if youtube && work.job.selected_formats.is_empty() {
                let formats = selected
                    .iter()
                    .map(|s| s.format.clone())
                    .collect::<Vec<_>>();
                self.store
                    .pin_formats(work.job.id, &formats, quality)
                    .await
                    .map_err(|e| e.at(Stage::Selection))?;
            }
            self.download_inputs(work, flight, &temp, extracted, selected, media_limit).await?
        };
        let youtube = extracted.info.platform == "youtube";
        let audio_only = work.request.audio_only || work.request.output.audio();
        if inputs.is_empty() || inputs.len() > 2 {
            return Err(Error::unsupported(
                "Unsupported combination of media tracks",
            ));
        }
        let mut output = work.request.output;
        // A filename or MIME type cannot prove that a stream contains no video.
        // Probe and map only the real audio stream, with no re-encoding.
        if output == Output::Original && (inputs.len() > 1 || audio_only) {
            output = Output::Mkv;
        }
        let ext = if audio_only && output == Output::Mkv {
            "mka"
        } else {
            output.ext().unwrap_or(inputs[0].ext)
        };
        let filename = format!("media.{ext}");
        let destination = staging.join(&filename);
        let bytes = if output == Output::Original {
            fs::rename(&inputs[0].path, &destination).await?;
            inputs[0].bytes
        } else {
            flight.phase.store(2, Ordering::Relaxed);
            let _slot = tokio::select! {
                biased;
                () = token.cancelled() => return Err(Error::cancelled()),
                slot = self.media_slots.acquire() => slot.map_err(|_| Error::internal())?,
            };
            let paths: Vec<_> = inputs.iter().map(|input| input.path.clone()).collect();
            let opts = Convert {
                inputs: &paths,
                output: &destination,
                format: output,
                audio_only,
                transcode: work.request.transcode,
                max_bytes: media_limit,
            };
            self.media
                .convert(opts, &flight.processing, token)
                .await
                .map_err(|e| e.at(Stage::Processing))?
        };

        let verified = if youtube {
            flight.phase.store(5, Ordering::Relaxed);
            let _slot = tokio::select! {
                biased;
                () = token.cancelled() => return Err(Error::cancelled()),
                slot = self.media_slots.acquire() => slot.map_err(|_| Error::internal())?,
            };
            let audio = track_role(&selected, |f| f.has_audio);
            let video = track_role(&selected, |f| f.has_video);
            let expected = Verify {
                extension: ext,
                expect_video: if audio_only {
                    Some(false)
                } else {
                    video.or(Some(true))
                },
                expect_audio: if audio_only { Some(true) } else { audio },
                duration_seconds: extracted.info.duration_seconds,
            };
            Some(
                self.media
                    .verify(&destination, expected, token)
                    .await
                    .map_err(|e| e.at(Stage::Verification))?,
            )
        } else {
            None
        };

        flight.phase.store(3, Ordering::Relaxed);
        let mut artifacts = vec![Artifact {
            id: "media".into(),
            name: filename,
            content_type: if ext == "webm" && verified.as_ref().is_some_and(|v| !v.has_video) {
                "audio/webm".into()
            } else {
                media_content_type(ext).into()
            },
            bytes,
            media: verified,
        }];
        for id in &work.request.caption_ids {
            let asset = extracted
                .captions
                .iter()
                .find(|a| a.id == *id)
                .ok_or_else(|| Error::invalid("Unknown caption id"))?;
            artifacts.push(self.sidecar(asset, &staging, false, token).await?);
        }
        if work.request.include_thumbnail {
            let asset = extracted
                .thumbnails
                .first()
                .ok_or_else(|| Error::unsupported("No thumbnail is available"))?;
            artifacts.push(self.sidecar(asset, &staging, true, token).await?);
        }
        if token.is_cancelled() {
            return Err(Error::cancelled());
        }
        remove_dir(&temp).await.map_err(|e| e.at(Stage::Publish))?;
        fs::rename(&staging, &published)
            .await
            .map_err(|e| Error::from(e).at(Stage::Publish))?;
        Ok(artifacts)
    }

    async fn external_inputs(
        &self, external: &ExternalYoutube, work: &Work, flight: &Flight, temp: &Path,
        media_limit: u64,
    ) -> Result<(Extracted, Vec<Stream>, Vec<LocalTrack>)> {
        let token = &flight.token;
        if !work.request.caption_ids.is_empty() || work.request.include_thumbnail {
            return Err(Error::unsupported("External YouTube backend does not yet support captions or thumbnails").at(Stage::Selection));
        }
        let id = youtube_video_id(&work.request.url)?;
        let directory = temp.join("external");
        // External child downloads are not resumed or mixed with native range files.
        remove_dir(&directory).await?;
        ensure_dir(&directory).await?;
        let info = external.extract_in(&work.request.url, &directory, token).await?;
        let (selected, quality) = select_external_youtube(
            &info, &work.request, &work.job.selected_formats, media_limit,
        )
        .map_err(|e| e.at(Stage::Selection))?;
        if selected.is_empty() || selected.len() > 2
            || (selected.len() == 2 && selected.iter().any(|s| s.protocol != Protocol::Http)) {
            return Err(Error::unsupported("Choose one external format or two HTTP tracks").at(Stage::Selection));
        }
        let total = selected.iter().try_fold(0u64, |sum, format| sum.checked_add(format.bytes?));
        if total.is_some_and(|size| size > media_limit) {
            return Err(Error::limit("External selected tracks exceed the configured size").at(Stage::Selection));
        }
        if work.job.selected_formats.is_empty() {
            self.store.pin_formats(work.job.id, &selected, quality).await.map_err(|e| e.at(Stage::Selection))?;
        }
        flight.total.store(total.unwrap_or_default(), Ordering::Relaxed);
        let mut inputs = Vec::new();
        let mut used = 0u64;
        for format in &selected {
            let remaining = media_limit.saturating_sub(used);
            if remaining == 0 {
                return Err(Error::limit("The selected tracks exceed the configured size limit").at(Stage::MediaFetch));
            }
            flight.phase.store(1, Ordering::Relaxed);
            let track = external.download(&id, format, info.duration_seconds,
                &directory, remaining, token)
                .await.map_err(|e| e.at(Stage::MediaFetch))?;
            used = used.checked_add(track.bytes).ok_or_else(|| Error::limit("External media size overflow"))?;
            flight.external_bytes.store(used, Ordering::Relaxed);
            flight.phase.store(5, Ordering::Relaxed);
            let _slot = tokio::select! {
                biased;
                () = token.cancelled() => return Err(Error::cancelled()),
                slot = self.media_slots.acquire() => slot.map_err(|_| Error::internal())?,
            };
            self.media.verify_selected(&track.path, track.ext, format, info.duration_seconds, token)
                .await.map_err(|e| e.at(Stage::Verification))?;
            inputs.push(track);
        }

        // These descriptors are used solely for shared final FFprobe role
        // verification; no URL is passed to the native downloader.
        let streams = selected.into_iter().map(|format| Stream {
            format, url: None, scope: Scope::YoutubeMedia,
        }).collect::<Vec<_>>();
        let extracted = Extracted { info, streams: vec![], captions: vec![], thumbnails: vec![] };
        Ok((extracted, streams, inputs))
    }

    async fn download_inputs(
        &self,
        work: &Work,
        flight: &Flight,
        temp: &Path,
        mut extracted: Extracted,
        mut selected: Vec<Stream>,
        media_limit: u64,
    ) -> Result<(Extracted, Vec<Stream>, Vec<LocalTrack>)> {
        let token = &flight.token;
        let youtube = extracted.info.platform == "youtube";
        let audio_only = work.request.audio_only || work.request.output.audio();
        let total = selected.iter().try_fold(0u64, |sum, s| sum.checked_add(s.format.bytes?));
        if total.is_some_and(|size| size > media_limit) {
            return Err(Error::limit("The selected tracks exceed the configured size limit").at(Stage::Selection));
        }
        flight
            .total
            .store(total.unwrap_or_default(), Ordering::Relaxed);
        for i in 0..2 {
            if selected
                .get(i)
                .is_none_or(|s| s.format.protocol != Protocol::Http)
            {
                remove_dir(&temp.join(format!("source-{i}"))).await?;
            }
        }
        let mut inputs = Vec::<LocalTrack>::new();
        let mut remaining = media_limit;
        let mut refreshed = false;
        flight.phase.store(1, Ordering::Relaxed);
        for i in 0..selected.len() {
            let directory = temp.join(format!("source-{i}"));
            loop {
                let stream = &selected[i];
                let stage = Stage::MediaFetch;
                if remaining == 0 || stream.format.bytes.is_some_and(|n| n > remaining) {
                    return Err(
                        Error::limit("Selected format exceeds the configured file size").at(stage),
                    );
                }
                let url = stream.url.clone().ok_or_else(Error::internal)?;
                let req = Download {
                    url: url.clone(),
                    scope: stream.scope,
                    protocol: stream.format.protocol,
                    ext_hint: stream.format.container.as_deref(),
                    directory: &directory,
                    audio_only,
                    max_bytes: remaining,
                };
                match self.downloader.download(req, &flight.meter, token).await {
                    Ok(tracks) => {
                        if youtube
                            && stream.format.protocol == Protocol::Http
                            && stream.format.bytes.is_some_and(|expected| {
                                tracks.first().is_none_or(|track| track.bytes != expected)
                            })
                        {
                            return Err(Error::new(
                                Code::ResourceChanged,
                                "YouTube media size did not match the selected format",
                            )
                            .at(stage));
                        }
                        for track in &tracks {
                            remaining = remaining.checked_sub(track.bytes).ok_or_else(|| {
                                Error::limit("The downloaded tracks exceed the configured size limit").at(stage)
                            })?;
                        }
                        inputs.extend(tracks);
                        break;
                    }
                    Err(error) if youtube && !refreshed && error.code == Code::LinksExpired => {
                        // One ordinary extraction refresh, never a different client identity
                        // or transformation. Existing range-cache checks still apply to the
                        // new URL and strong resource validators.
                        refreshed = true;
                        flight.phase.store(4, Ordering::Relaxed);
                        flight.total.store(0, Ordering::Relaxed);
                        let fresh = self
                            .extractors
                            .extract(&work.request.url, token)
                            .await
                            .map_err(|e| e.at(Stage::LinkRefresh))?;
                        let pinned = selected
                            .iter()
                            .map(|s| s.format.clone())
                            .collect::<Vec<_>>();
                        let next = fresh
                            .reselect(&pinned)
                            .map_err(|e| e.at(Stage::LinkRefresh))?;
                        if next[i].url.as_ref() == Some(&url) {
                            let mut error = error.at(Stage::LinkRefresh);
                            error.message = "YouTube rejected the media address and did not issue a replacement for the same format".into();
                            return Err(error);
                        }
                        selected = next;
                        extracted = fresh;
                        flight.phase.store(1, Ordering::Relaxed);
                    }
                    Err(error) => return Err(error.at(stage)),
                }
            }
        }
        Ok((extracted, selected, inputs))
    }

    async fn sidecar(
        &self,
        asset: &Asset,
        staging: &Path,
        image: bool,
        token: &CancellationToken,
    ) -> Result<Artifact> {
        let (_, data) = self
            .http
            .get_bytes(
                asset.url.clone(),
                asset.scope,
                self.cfg.limits.max_metadata_bytes,
                token,
            )
            .await?;
        let ext = if image {
            if data.starts_with(&[0xff, 0xd8, 0xff]) {
                "jpg"
            } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
                "png"
            } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
                "webp"
            } else {
                return Err(Error::unsupported(
                    "Thumbnail is not a supported image format",
                ));
            }
        } else {
            let trimmed = std::str::from_utf8(&data)
                .map_err(|_| Error::unsupported("Unsupported caption encoding"))?
                .trim_start_matches('\u{feff}')
                .trim_start();
            if trimmed.starts_with("WEBVTT") {
                "vtt"
            } else if trimmed.starts_with("<?xml")
                || trimmed.starts_with("<timedtext")
                || trimmed.starts_with("<transcript")
            {
                "xml"
            } else if trimmed.starts_with('{')
                && serde_json::from_slice::<serde_json::Value>(&data).is_ok()
            {
                "json"
            } else {
                return Err(Error::unsupported(
                    "Upstream did not return usable captions",
                ));
            }
        };
        let id = if image { "thumbnail" } else { &asset.id };
        if !valid_file_name(id) {
            return Err(Error::internal());
        }
        let name = format!("{id}.{ext}");
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(staging.join(&name))
            .await?;
        file.write_all(&data).await?;
        file.sync_data().await?;
        Ok(Artifact {
            id: id.into(),
            name,
            content_type: media_content_type(ext).into(),
            bytes: data.len() as u64,
            media: None,
        })
    }

    async fn clean_one(&self, id: Uuid) -> Result<()> {
        let _gate = self.file_gate.lock().await;
        if self
            .readers
            .lock()
            .map_err(|_| Error::internal())?
            .contains_key(&id)
        {
            return Ok(());
        }
        remove_dir(&self.root.join(id.to_string())).await?;
        self.store.cleaned(id).await?;
        Ok(())
    }

    async fn cleanup(&self) -> Result<()> {
        for id in self.store.expiring().await? {
            if let Err(err) = self.clean_one(id).await {
                tracing::warn!(%id, code = ?err.code, "Deferred job file cleanup");
            }
        }
        self.store.prune().await
    }

    async fn janitor(self: Arc<Self>) {
        loop {
            tokio::select! {
                () = self.stop.cancelled() => break,
                () = tokio::time::sleep(Duration::from_secs(self.cfg.limits.cleanup_interval_seconds)) => {
                    if let Err(err) = self.cleanup().await { tracing::warn!(code = ?err.code, "Retention sweep failed"); }
                }
            }
        }
    }

    async fn webhooks(self: Arc<Self>) {
        while !self.stop.is_cancelled() {
            match self.store.next_event().await {
                Ok(Some(event)) => {
                    let mut retry = false;
                    if let Some(url) = self
                        .cfg
                        .webhooks
                        .get(&event.tenant)
                        .and_then(|u| parse_url(u).ok())
                    {
                        let outcome = tokio::time::timeout(
                            Duration::from_secs(25),
                            self.http.post_json(
                                url,
                                Scope::Webhook,
                                HeaderMap::new(),
                                &event.payload,
                                &self.stop,
                            ),
                        )
                        .await;
                        if self.stop.is_cancelled() {
                            break;
                        }
                        retry = match outcome {
                            Ok(Ok(response)) => {
                                response.status().as_u16() == 429
                                    || response.status().is_server_error()
                            }
                            Ok(Err(err)) => err.retryable,
                            Err(_) => true,
                        };
                        if retry {
                            tracing::warn!(
                                attempt = event.attempts + 1,
                                "Completion webhook delivery failed"
                            );
                        }
                    }
                    if let Err(err) = self.store.event_result(&event, retry).await {
                        tracing::warn!(code = ?err.code, "Cannot persist webhook status");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
                result => {
                    if let Err(err) = result {
                        tracing::warn!(code = ?err.code, "Cannot read webhook outbox");
                    }
                    tokio::select! {
                        () = self.stop.cancelled() => break,
                        () = tokio::time::sleep(Duration::from_secs(1)) => {},
                    }
                }
            }
        }
    }
}

async fn finish_on_shutdown(
    id: Uuid,
    write: impl Future<Output = Result<Option<State>>>,
) -> Option<State> {
    // Preserve a write already in flight; on timeout, startup recovery handles
    // the still-running row. Never clean up an unconfirmed outcome here.
    match tokio::time::timeout(FINALIZATION_SHUTDOWN_GRACE, write).await {
        Ok(Ok(state)) => state,
        Ok(Err(err)) => {
            tracing::warn!(%id, code = ?err.code, "Final job state deferred to startup recovery");
            None
        }
        Err(_) => {
            tracing::warn!(%id, "Final job state deferred at the shutdown deadline");
            None
        }
    }
}

fn track_role(selected: &[Stream], role: impl Fn(&Format) -> Option<bool>) -> Option<bool> {
    if selected.iter().any(|s| role(&s.format) == Some(true)) {
        Some(true)
    } else if selected.iter().all(|s| role(&s.format) == Some(false)) {
        Some(false)
    } else {
        None
    }
}

async fn initialize_root(path: &Path) -> Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).await?;
    if !safe_dir_exists(path).await? {
        return Err(Error::new(Code::Storage, "Storage root is unavailable"));
    }
    Ok(fs::canonicalize(path).await?)
}

fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

async fn clean_stale_inputs(temp: &Path) -> Result<()> {
    for i in 0..2 {
        let source = temp.join(format!("source-{i}"));
        if !safe_dir_exists(&source).await? {
            continue;
        }
        let mut entries = fs::read_dir(source).await?;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_name() == "ranges" {
                continue;
            }
            let path = entry.path();
            if entry.file_type().await?.is_dir() {
                remove_dir(&path).await?;
            } else {
                remove_file(&path).await?;
            }
        }
    }
    Ok(())
}
