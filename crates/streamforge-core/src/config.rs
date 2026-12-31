use crate::{Error, Result, http::parse_url};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub api_keys: BTreeMap<String, String>,
    pub network: Network,
    pub limits: Limits,
    pub media: Media,
    pub youtube: Youtube,
    pub webhooks: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".parse().expect("static address"),
            data_dir: "data".into(),
            api_keys: BTreeMap::new(),
            network: Network::default(),
            limits: Limits::default(),
            media: Media::default(),
            youtube: Youtube::default(),
            webhooks: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Egress {
    #[default]
    #[serde(alias = "off")]
    System,
    Tun,
    Proxy,
}

impl Egress {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Tun => "tun",
            Self::Proxy => "proxy",
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    pub source_hosts: Vec<String>,
    pub webhook_hosts: Vec<String>,
    pub allow_http: bool,
    pub egress: Egress,
    pub tun_local_address: Option<IpAddr>,
    pub http_proxy: Option<String>,
    pub loopback_fixture_origin: Option<String>,
    pub connect_timeout_seconds: u64,
    pub read_timeout_seconds: u64,
    pub max_redirects: u8,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            source_hosts: vec![],
            webhook_hosts: vec![],
            allow_http: false,
            egress: Egress::System,
            tun_local_address: None,
            http_proxy: None,
            loopback_fixture_origin: None,
            connect_timeout_seconds: 10,
            read_timeout_seconds: 20,
            max_redirects: 4,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Media {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub timeout_seconds: u64,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            timeout_seconds: 1_800,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YoutubeBackend {
    #[default]
    Native,
    External,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Youtube {
    pub backend: YoutubeBackend,
    pub executable: Option<PathBuf>,
    pub sha256: Option<String>,
    pub node: Option<PathBuf>,
    // The operator must explicitly acknowledge a separate trusted egress
    // boundary; external networking does not use native SSRF pinning.
    pub trusted_egress: bool,
    pub max_duration_seconds: u64,
    // External YouTube quality cap on the shorter side (height if width is unknown).
    pub max_height: u32,
    pub bytes_per_second: u64,
}
// Child runtime extraction (512 MiB) and private home (256 MiB).
pub const EXTERNAL_SCRATCH_OVERHEAD: u64 = 768 * 1024 * 1024;

impl Default for Youtube {
    fn default() -> Self {
        Self {
            backend: YoutubeBackend::Native,
            executable: None,
            sha256: None,
            node: None,
            trusted_egress: false,
            max_duration_seconds: 3600,
            max_height: 4320,
            bytes_per_second: 2 * 1024 * 1024,
        }
    }
}
impl Youtube {
    pub fn validate(&self, media: &Media, network: &Network) -> Result<()> {
        if self.backend == YoutubeBackend::Native {
            return Ok(());
        }
        let absolute = |path: Option<&Path>| path.is_some_and(Path::is_absolute);
        if !self.trusted_egress
            || network.loopback_fixture_origin.is_some()
            || !absolute(self.executable.as_deref())
            || !absolute(self.node.as_deref())
            || !media.ffmpeg.is_absolute()
            || !media.ffprobe.is_absolute()
            || !self.sha256.as_deref().is_some_and(|s| s.len() == 64
                && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || !(1..=86400).contains(&self.max_duration_seconds)
            || !(144..=4320).contains(&self.max_height)
            || !(1024..=100 * 1024 * 1024).contains(&self.bytes_per_second)
        {
            return Err(Error::invalid(
                "External YouTube requires trusted_egress, absolute executable/Node/FFmpeg/ffprobe paths, SHA256 and valid limits",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub workers: usize,
    pub per_tenant_running: u32,
    pub per_tenant_queue: u32,
    pub max_active_jobs: u32,
    pub max_records: u32,
    pub concurrent_transfers: usize,
    pub segment_parallelism: usize,
    pub max_segments: usize,
    pub max_manifest_bytes: usize,
    pub max_metadata_bytes: usize,
    pub range_chunk_bytes: u64,
    pub max_artifact_bytes: u64,
    pub max_storage_bytes: u64,
    // Set internally from the selected backend, not by arbitrary config.
    #[serde(skip)]
    pub external_scratch_bytes: u64,
    pub max_job_attempts: u32,
    pub transfer_retries: u32,
    pub job_timeout_seconds: u64,
    pub result_ttl_seconds: u64,
    pub history_ttl_seconds: u64,
    pub rate_per_minute: u32,
    pub max_sse_clients: usize,
    pub max_file_readers: usize,
    pub max_extractors: usize,
    pub cleanup_interval_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            workers: 3,
            per_tenant_running: 2,
            per_tenant_queue: 50,
            max_active_jobs: 500,
            max_records: 20_000,
            concurrent_transfers: 24,
            segment_parallelism: 6,
            max_segments: 8_192,
            max_manifest_bytes: 2 * 1024 * 1024,
            max_metadata_bytes: 4 * 1024 * 1024,
            range_chunk_bytes: 8 * 1024 * 1024,
            max_artifact_bytes: 1024 * 1024 * 1024,
            max_storage_bytes: 24 * 1024 * 1024 * 1024,
            external_scratch_bytes: 0,
            max_job_attempts: 3,
            transfer_retries: 3,
            job_timeout_seconds: 3_600,
            result_ttl_seconds: 86_400,
            history_ttl_seconds: 604_800,
            rate_per_minute: 120,
            max_sse_clients: 64,
            max_file_readers: 32,
            max_extractors: 16,
            cleanup_interval_seconds: 30,
        }
    }
}

impl Limits {
    pub fn reservation_bytes(&self) -> u64 {
        // Two selected inputs, temporary assembly/mux and sidecars.
        self.max_artifact_bytes
            .saturating_mul(4)
            .saturating_add((self.max_metadata_bytes as u64).saturating_mul(10))
            .saturating_add(self.external_scratch_bytes)
    }

    fn validate(&self) -> Result<()> {
        let valid = (1..=64).contains(&self.workers)
            && (1..=self.workers as u32).contains(&self.per_tenant_running)
            && (1..=50_000).contains(&self.per_tenant_queue)
            && (self.per_tenant_queue..=50_000).contains(&self.max_active_jobs)
            && (self.max_active_jobs..=500_000).contains(&self.max_records)
            && (1..=128).contains(&self.concurrent_transfers)
            && (1..=self.concurrent_transfers).contains(&self.segment_parallelism)
            && (1..=100_000).contains(&self.max_segments)
            && (1_024..=16 * 1024 * 1024).contains(&self.max_manifest_bytes)
            && (1_024..=32 * 1024 * 1024).contains(&self.max_metadata_bytes)
            && (16_384..=128 * 1024 * 1024).contains(&self.range_chunk_bytes)
            && (1_024..=1024_u64.pow(4)).contains(&self.max_artifact_bytes)
            && (self.reservation_bytes()..=1024_u64.pow(5)).contains(&self.max_storage_bytes)
            && (1..=8).contains(&self.max_job_attempts)
            && self.transfer_retries <= 8
            && (1..=86_400).contains(&self.job_timeout_seconds)
            && (1..=31_536_000).contains(&self.result_ttl_seconds)
            && (self.result_ttl_seconds..=63_072_000).contains(&self.history_ttl_seconds)
            && (1..=60_000).contains(&self.rate_per_minute)
            && (1..=1024).contains(&self.max_sse_clients)
            && (1..=1024).contains(&self.max_file_readers)
            && (1..=128).contains(&self.max_extractors)
            && (1..=3_600).contains(&self.cleanup_interval_seconds);
        if !valid {
            return Err(Error::invalid("One or more resource limits are invalid"));
        }
        Ok(())
    }
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let cfg = Self::read(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Diagnostics do not start a listener, open a database, or require API keys.
    pub fn load_for_diagnostics(path: Option<&Path>) -> Result<Self> {
        let cfg = Self::read(path)?;
        cfg.network.validate()?;
        cfg.limits.validate()?;
        cfg.youtube.validate(&cfg.media, &cfg.network)?;
        Ok(cfg)
    }

    fn read(path: Option<&Path>) -> Result<Self> {
        let mut cfg = if let Some(path) = path {
            let input = std::fs::read_to_string(path)?;
            toml::from_str(&input).map_err(|_| {
                Error::invalid("Invalid TOML configuration (check field names and types)")
            })?
        } else {
            Self::default()
        };
        if let Ok(value) = std::env::var("STREAMFORGE_BIND") {
            cfg.bind = value
                .parse()
                .map_err(|_| Error::invalid("Invalid STREAMFORGE_BIND"))?;
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_DATA_DIR") {
            cfg.data_dir = value.into();
        }
        if let Ok(key) = std::env::var("STREAMFORGE_API_KEY") {
            cfg.api_keys.insert("default".to_owned(), key);
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_FFMPEG") {
            cfg.media.ffmpeg = value.into();
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_FFPROBE") {
            cfg.media.ffprobe = value.into();
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_EGRESS") {
            cfg.network.egress = match value.to_str() {
                Some("system" | "off") => Egress::System,
                Some("tun") => Egress::Tun,
                Some("proxy") => Egress::Proxy,
                _ => {
                    return Err(Error::invalid(
                        "STREAMFORGE_EGRESS must be system, tun, or proxy",
                    ));
                }
            };
        }
        // Turning the mode off must work even when an old TUN address is still set.
        if cfg.network.egress == Egress::Tun
            && let Some(value) = std::env::var_os("STREAMFORGE_TUN_LOCAL_ADDRESS")
        {
            cfg.network.tun_local_address = Some(
                value
                    .to_str()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| Error::invalid("Invalid STREAMFORGE_TUN_LOCAL_ADDRESS"))?,
            );
        }
        if cfg.network.egress == Egress::Proxy
            && let Some(value) = std::env::var_os("STREAMFORGE_HTTP_PROXY")
        {
            cfg.network.http_proxy = Some(
                value
                    .into_string()
                    .map_err(|_| Error::invalid("Invalid STREAMFORGE_HTTP_PROXY"))?,
            );
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_YOUTUBE_BACKEND") {
            cfg.youtube.backend = match value.to_str() {
                Some("native") => YoutubeBackend::Native,
                Some("external") => YoutubeBackend::External,
                _ => return Err(Error::invalid("STREAMFORGE_YOUTUBE_BACKEND must be native or external")),
            };
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_YOUTUBE_EXECUTABLE") {
            cfg.youtube.executable = Some(value.into());
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_YOUTUBE_SHA256") {
            cfg.youtube.sha256 = Some(value.into_string()
                .map_err(|_| Error::invalid("Invalid STREAMFORGE_YOUTUBE_SHA256"))?);
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_YOUTUBE_NODE") {
            cfg.youtube.node = Some(value.into());
        }
        if let Some(value) = std::env::var_os("STREAMFORGE_YOUTUBE_TRUSTED_EGRESS") {
            cfg.youtube.trusted_egress = match value.to_str() {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(Error::invalid("STREAMFORGE_YOUTUBE_TRUSTED_EGRESS must be true or false")),
            };
        }
        cfg.apply_backend_limits();
        Ok(cfg)
    }

    pub fn apply_backend_limits(&mut self) {
        self.limits.external_scratch_bytes = if self.youtube.backend == YoutubeBackend::External {
            EXTERNAL_SCRATCH_OVERHEAD
        } else { 0 };
    }

    pub fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        let mut used = BTreeSet::new();
        if self.api_keys.is_empty()
            || self.api_keys.len() > 128
            || self.api_keys.iter().any(|(tenant, key)| {
                tenant.is_empty()
                    || tenant.len() > 64
                    || !tenant
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                    || !(16..=256).contains(&key.len())
                    || !key.bytes().all(|b| b.is_ascii_graphic())
                    || !used.insert(key.as_str())
            })
        {
            return Err(Error::invalid(
                "Configure 1 to 128 distinct API keys, each 16 to 256 visible ASCII characters",
            ));
        }
        if self.data_dir.as_os_str().is_empty()
            || self.media.ffmpeg.as_os_str().is_empty()
            || self.media.ffprobe.as_os_str().is_empty()
            || !(1..=86_400).contains(&self.media.timeout_seconds)
        {
            return Err(Error::invalid("Invalid data or media configuration"));
        }
        if self.network.loopback_fixture_origin.is_some() && !self.bind.ip().is_loopback() {
            return Err(Error::invalid(
                "Fixture mode requires a loopback API bind address",
            ));
        }
        self.network.validate()?;
        self.youtube.validate(&self.media, &self.network)?;
        if self.network.egress == Egress::Proxy && !self.webhooks.is_empty() {
            return Err(Error::invalid(
                "YouTube proxy mode cannot be used with webhooks",
            ));
        }
        for (tenant, endpoint) in &self.webhooks {
            if !self.api_keys.contains_key(tenant) {
                return Err(Error::invalid("Webhook tenant is not configured"));
            }
            let url = parse_url(endpoint)?;
            if url.scheme() != "https"
                || url.port_or_known_default() != Some(443)
                || !url
                    .host_str()
                    .is_some_and(|host| self.network.webhook_hosts.iter().any(|h| host == h))
            {
                return Err(Error::invalid(
                    "Webhook endpoints must use an allowed HTTPS host on port 443",
                ));
            }
        }
        Ok(())
    }
}

impl Network {
    pub fn outbound_bind(&self) -> Result<Option<IpAddr>> {
        if self.egress != Egress::Tun {
            return Ok(None);
        }
        if self.loopback_fixture_origin.is_some() {
            return Err(Error::invalid(
                "TUN mode is incompatible with loopback fixture mode",
            ));
        }
        let ip = self.tun_local_address.ok_or_else(|| {
            Error::invalid("TUN mode needs the existing adapter's unicast IP address")
        })?;
        let valid = match ip {
            IpAddr::V4(v) => {
                v.octets()[0] != 0
                    && !v.is_loopback()
                    && !v.is_link_local()
                    && !v.is_multicast()
                    && !v.is_broadcast()
                    && v.octets()[0] < 224
            }
            IpAddr::V6(v) => {
                !v.is_unspecified()
                    && !v.is_loopback()
                    && !v.is_unicast_link_local()
                    && !v.is_multicast()
                    && v.to_ipv4_mapped().is_none()
            }
        };
        if !valid {
            return Err(Error::invalid(
                "TUN address must be a non-loopback unicast IP",
            ));
        }
        Ok(Some(ip))
    }

    pub fn proxy_url(&self) -> Result<Option<url::Url>> {
        if self.egress != Egress::Proxy {
            return Ok(None);
        }
        if self.loopback_fixture_origin.is_some() {
            return Err(Error::invalid(
                "YouTube proxy mode is incompatible with loopback fixture mode",
            ));
        }
        let invalid = || {
            Error::invalid(
                "YouTube HTTP proxy must be a loopback URL such as http://127.0.0.1:PORT without credentials",
            )
        };
        let url =
            parse_url(self.http_proxy.as_deref().ok_or_else(invalid)?).map_err(|_| invalid())?;
        let local = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
            Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
            _ => false,
        };
        // URL normalizes port 80 away; use a different local proxy port.
        if !local
            || url.scheme() != "http"
            || url.port().is_none_or(|p| p == 0)
            || url.path() != "/"
            || url.query().is_some()
        {
            return Err(invalid());
        }
        Ok(Some(url))
    }

    pub fn validate(&self) -> Result<()> {
        self.outbound_bind()?;
        self.proxy_url()?;
        if self.source_hosts.len() > 128
            || self.webhook_hosts.len() > 128
            || self
                .source_hosts
                .iter()
                .chain(&self.webhook_hosts)
                .any(|h| !valid_host(h))
            || !(1..=60).contains(&self.connect_timeout_seconds)
            || !(1..=180).contains(&self.read_timeout_seconds)
            || self.max_redirects > 10
        {
            return Err(Error::invalid("Invalid network policy or timeout"));
        }
        if let Some(origin) = &self.loopback_fixture_origin {
            let url = parse_url(origin)?;
            if url.scheme() != "http"
                || url.host_str() != Some("127.0.0.1")
                || url.port().is_none()
                || url.path() != "/"
                || url.query().is_some()
            {
                return Err(Error::invalid(
                    "Fixture origin must be http://127.0.0.1:<port>",
                ));
            }
        }
        Ok(())
    }
}

fn valid_host(h: &str) -> bool {
    h.len() <= 253
        && h.contains('.')
        && h.parse::<std::net::IpAddr>().is_err()
        && h.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auth_and_fixture_stay_explicit() {
        let mut cfg = Config::default();
        assert!(cfg.validate().is_err());
        cfg.api_keys
            .insert("tenant".into(), "test-key-not-for-production".into());
        cfg.network.loopback_fixture_origin = Some("http://127.0.0.1:8818".into());
        assert!(cfg.validate().is_ok());
        cfg.bind = "0.0.0.0:8080".parse().unwrap();
        assert!(cfg.validate().is_err());
    }
}

#[cfg(test)]
mod egress_tests {
    use super::*;

    #[test]
    fn tun_is_explicit_and_never_uses_loopback_or_wildcard() {
        let mut network = Network {
            egress: Egress::Tun,
            ..Network::default()
        };
        assert!(network.outbound_bind().is_err());
        for ip in ["0.0.0.0", "127.0.0.1", "fe80::1", "::", "::ffff:10.1.1.5"] {
            network.tun_local_address = Some(ip.parse().unwrap());
            assert!(network.outbound_bind().is_err(), "{ip}");
        }
        let ip = "10.1.1.4".parse().unwrap();
        network.tun_local_address = Some(ip);
        assert_eq!(network.outbound_bind().unwrap(), Some(ip));
        network.egress = Egress::System;
        assert_eq!(network.outbound_bind().unwrap(), None);
    }
    #[test]
    fn proxy_accepts_only_explicit_local_http_endpoints() {
        let mut network = Network {
            egress: Egress::Proxy,
            ..Network::default()
        };
        for url in [
            "http://localhost:8888",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://user:secret@127.0.0.1:8888",
            "http://[::1]:8888/config",
            "http://127.0.0.1:8888?secret=x",
            "https://127.0.0.1:8888",
            "http://10.1.1.1:8888",
            "http://example.test:8888",
        ] {
            network.http_proxy = Some(url.into());
            assert!(network.proxy_url().is_err(), "{url}");
        }
        for url in ["http://127.0.0.1:8888", "http://[::1]:8888"] {
            network.http_proxy = Some(url.into());
            assert!(network.proxy_url().unwrap().is_some());
        }
        network.egress = Egress::System;
        assert!(network.proxy_url().unwrap().is_none());
    }
}
