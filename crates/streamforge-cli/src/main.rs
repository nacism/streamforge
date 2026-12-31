#![forbid(unsafe_code)]

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::{Client, Method, Response, StatusCode};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use streamforge_core::{
    Stage,
    config::Config,
    http::{Http, parse_url, youtube_input_host},
    model::{Job, JobRequest, Output, State},
};
use streamforge_engine::Engine;
use streamforge_extractors::Registry;
use streamforge_media::Processor;
use tokio::{fs, io::AsyncWriteExt, net::TcpListener};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about = "StreamForge media download service and client")]
struct Cli {
    #[arg(long, global = true, env = "STREAMFORGE_CONFIG")]
    config: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "STREAMFORGE_SERVER",
        default_value = "http://127.0.0.1:8080"
    )]
    server: String,
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    /// Start the API server and persistent workers.
    Serve,
    /// Check local media tools or the normal YouTube metadata path without downloading media.
    Doctor {
        #[arg(long, value_name = "URL")]
        youtube: Option<String>,
    },
    /// Obtain the available metadata, streams and attachments.
    Extract { url: String },
    /// Queue a media download. Use --wait for the final JSON state.
    #[command(visible_alias = "submit")]
    Download(DownloadArgs),
    /// List this tenant's recent jobs.
    Jobs {
        #[arg(long, default_value_t = 30)]
        limit: u32,
        #[arg(long, default_value_t = 0)]
        offset: u32,
    },
    /// Inspect one job.
    Status { id: String },
    /// Cancel a queued or running job.
    Cancel { id: String },
    /// Stream a completed artifact into a new local file.
    Fetch {
        id: String,
        #[arg(long, default_value = "media")]
        artifact: String,
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Args)]
struct DownloadArgs {
    url: String,
    #[arg(long = "format-id")]
    formats: Vec<String>,
    #[arg(long, value_enum, default_value = "original")]
    container: Container,
    #[arg(long)]
    audio_only: bool,
    #[arg(long)]
    transcode: bool,
    /// Optional stricter ceiling for media inputs and final output, in bytes.
    #[arg(long)]
    max_output_bytes: Option<u64>,
    #[arg(long = "caption-id")]
    captions: Vec<String>,
    #[arg(long)]
    thumbnail: bool,
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    priority: i8,
    #[arg(long)]
    idempotency_key: Option<String>,
    #[arg(long)]
    wait: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Container {
    Original,
    Mp4,
    Mkv,
    Webm,
    M4a,
    Mp3,
}
impl From<Container> for Output {
    fn from(value: Container) -> Self {
        match value {
            Container::Original => Self::Original,
            Container::Mp4 => Self::Mp4,
            Container::Mkv => Self::Mkv,
            Container::Webm => Self::Webm,
            Container::M4a => Self::M4a,
            Container::Mp3 => Self::Mp3,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Cli::parse();
    match args.command {
        Operation::Serve => serve(args.config.as_deref()).await,
        Operation::Doctor { youtube } => doctor(args.config.as_deref(), youtube.as_deref()).await,
        cmd => run_client(&args.server, cmd).await,
    }
}

async fn serve(config: Option<&Path>) -> Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let config = Config::load(config)?;
    if config.network.loopback_fixture_origin.is_some() {
        tracing::warn!("Local fixture mode is on; do not expose this listener through a proxy");
    }
    let listener = TcpListener::bind(config.bind)
        .await
        .context("bind API listener")?;
    let stop = CancellationToken::new();
    let egress = config.network.egress.as_str();
    let engine = Engine::open(config, stop.clone()).await?;
    let api = streamforge_api::router(engine.clone());
    let workers = engine.spawn();
    tracing::info!(address = %listener.local_addr()?, egress, "StreamForge listening");
    let shutdown = stop.clone();
    let server = std::future::IntoFuture::into_future(
        axum::serve(listener, api).with_graceful_shutdown(shutdown.cancelled_owned()),
    );
    tokio::pin!(server);
    let server = tokio::select! {
        result = &mut server => result,
        () = shutdown_signal() => {
            stop.cancel();
            match tokio::time::timeout(Duration::from_secs(20), &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!("HTTP shutdown deadline reached");
                    Ok(())
                }
            }
        }
    };
    stop.cancel();
    workers.shutdown().await;
    server.context("API server stopped unexpectedly")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn doctor(path: Option<&Path>, youtube: Option<&str>) -> Result<()> {
    let cfg = Config::load_for_diagnostics(path)?;
    let token = CancellationToken::new();
    if let Some(url) = youtube {
        if !youtube_input_host(&parse_url(url)?) {
            bail!("doctor --youtube expects a YouTube video URL");
        }
        let route = cfg.network.egress.as_str();
        if let Some(info) = Engine::diagnose_external(&cfg, url, &token).await.map_err(diagnostic_error)? {
            let count = info.formats.iter().filter(|f| f.available).count();
            let protected = info.unavailable_reason.as_deref() == Some("protected_stream");
            print_json(serde_json::json!({
                "egress": route, "youtube_backend": "external",
                "metadata_only": true, "candidate_formats": count, "media": info,
            }))?;
            if count == 0 {
                let error = if protected {
                    streamforge_core::Error::new(streamforge_core::Code::AccessRestricted, "External extractor reported protected formats")
                } else {
                    streamforge_core::Error::unsupported("External extractor supplied no eligible media formats")
                };
                return Err(diagnostic_error(error.at(Stage::Selection)));
            }
            return Ok(());
        }
        let http = Http::new(cfg.network).map_err(diagnostic_error)?;
        let registry = Registry::new(http, cfg.limits.max_metadata_bytes);
        let extracted = tokio::time::timeout(
            Duration::from_secs(cfg.limits.job_timeout_seconds.min(50)),
            registry.extract(url, &token),
        )
        .await
        .context("YouTube metadata check timed out")?
        .map_err(diagnostic_error)?;
        let count = extracted.streams.iter().filter(|s| s.url.is_some()).count();
        let unavailable = (count == 0)
            .then(|| extracted.no_playable_youtube_error().at(Stage::Selection));
        print_json(serde_json::json!({
            "egress": route,
            "youtube_backend": "native",
            "metadata_only": true,
            "candidate_formats": count,
            "media": extracted.info,
        }))?;
        if let Some(error) = unavailable {
            return Err(diagnostic_error(error));
        }
        return Ok(());
    }
    let external = Engine::check_external_backend(&cfg).await.map_err(diagnostic_error)?;
    Processor::new(cfg.media).check(&token).await?;
    if external { println!("External YouTube extractor SHA256 verified"); }
    println!(
        "StreamForge {}: FFmpeg and ffprobe are available",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

fn diagnostic_error(error: streamforge_core::Error) -> anyhow::Error {
    let structured = serde_json::to_string(&error).unwrap_or_default();
    anyhow!("{structured}")
}

struct Api {
    client: Client,
    base: String,
    key: String,
}
impl Api {
    fn new(base: &str) -> Result<Self> {
        let parsed = parse_url(base)?;
        if parsed.query().is_some() {
            bail!("The API server URL cannot contain a query");
        }
        let key = std::env::var("STREAMFORGE_API_KEY")
            .context("Set STREAMFORGE_API_KEY for API client commands")?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(65))
            .build()?;
        Ok(Self {
            client,
            base: parsed.as_str().trim_end_matches('/').to_owned(),
            key,
        })
    }

    fn call(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}/api/v1/{path}", self.base))
            .header("x-api-key", &self.key)
    }

    async fn status(&self, id: &str) -> Result<Job> {
        let endpoint = format!("jobs/{}", identifier(id)?);
        parse_response(self.call(Method::GET, &endpoint).send().await?).await
    }
}

async fn run_client(server: &str, operation: Operation) -> Result<()> {
    let api = Api::new(server)?;
    match operation {
        Operation::Extract { url } => {
            let response = api
                .call(Method::POST, "extract")
                .json(&serde_json::json!({"url":url}))
                .send()
                .await?;
            print_json(parse_response::<serde_json::Value>(response).await?)
        }
        Operation::Download(args) => {
            let request = JobRequest {
                url: args.url,
                format_ids: args.formats,
                output: args.container.into(),
                max_output_bytes: args.max_output_bytes,
                audio_only: args.audio_only,
                transcode: args.transcode,
                caption_ids: args.captions,
                include_thumbnail: args.thumbnail,
                priority: args.priority,
            };
            let mut action = api.call(Method::POST, "jobs").json(&request);
            if let Some(key) = args.idempotency_key {
                action = action.header("idempotency-key", key);
            }
            let mut job: Job = parse_response(action.send().await?).await?;
            if args.wait {
                let id = job.id.to_string();
                let result = tokio::time::timeout(Duration::from_secs(86_400), async {
                    while !job.state.terminal() {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        job = api.status(&id).await?;
                    }
                    Ok::<_, anyhow::Error>(job)
                })
                .await;
                job = result.context("Wait deadline exceeded; job remains on the server")??;
            }
            let failure = args.wait && job.state != State::Completed;
            print_json(job)?;
            if failure {
                bail!("Job did not complete successfully");
            }
            Ok(())
        }
        Operation::Jobs { limit, offset } => {
            let response = api
                .call(Method::GET, "jobs")
                .query(&[("limit", limit), ("offset", offset)])
                .send()
                .await?;
            print_json(parse_response::<Vec<Job>>(response).await?)
        }
        Operation::Status { id } => print_json(api.status(&id).await?),
        Operation::Cancel { id } => {
            let response = api
                .call(Method::POST, &format!("jobs/{}/cancel", identifier(&id)?))
                .send()
                .await?;
            print_json(parse_response::<Job>(response).await?)
        }
        Operation::Fetch { id, artifact, out } => {
            let response = api
                .call(
                    Method::GET,
                    &format!("jobs/{}/files/{}", identifier(&id)?, identifier(&artifact)?),
                )
                .send()
                .await?;
            download_into(response, &out).await?;
            println!("{}", out.display());
            Ok(())
        }
        Operation::Serve | Operation::Doctor { .. } => unreachable!(),
    }
}

fn identifier(value: &str) -> Result<&str> {
    if value.is_empty()
        || value.len() > 100
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Invalid path identifier");
    }
    Ok(value)
}

async fn parse_response<T: serde::de::DeserializeOwned>(mut response: Response) -> Result<T> {
    let status = response.status();
    let mut buffer = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > (8 * 1024 * 1024usize).saturating_sub(buffer.len()) {
            bail!("API JSON response is too large");
        }
        buffer.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let summary = serde_json::from_slice::<streamforge_core::Error>(&buffer)
            .map(|e| diagnostic_error(e).to_string())
            .unwrap_or_else(|_| "API rejected the request".to_owned());
        return Err(anyhow!("HTTP {}: {summary}", status.as_u16()));
    }
    Ok(serde_json::from_slice(&buffer)?)
}

async fn download_into(mut response: Response, out: &Path) -> Result<()> {
    if response.status() != StatusCode::OK {
        return parse_response::<()>(response).await;
    }
    let expected = response
        .content_length()
        .context("Artifact response did not include its byte size")?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(out)
        .await
        .context("create output file (existing files are not overwritten)")?;
    let result = async {
        let mut bytes = 0u64;
        while let Some(chunk) = response.chunk().await? {
            bytes = bytes
                .checked_add(chunk.len() as u64)
                .context("Artifact size overflow")?;
            if bytes > expected {
                bail!("Artifact length mismatch");
            }
            file.write_all(&chunk).await?;
        }
        if bytes != expected {
            bail!("Artifact ended early");
        }
        file.sync_data().await?;
        Ok(())
    }
    .await;
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(out).await;
    }
    result
}

fn print_json(value: impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
