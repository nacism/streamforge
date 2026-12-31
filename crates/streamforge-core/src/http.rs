use crate::{
    Code, Error, Result,
    config::Network,
    error::{DnsError, MAX_RETRY_AFTER_SECONDS},
};
use reqwest::{
    Client, Method, Response, StatusCode,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{ACCEPT_ENCODING, HeaderMap, LOCATION, RANGE, RETRY_AFTER},
};
use serde_json::Value;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

pub const MAX_URL_BYTES: usize = 8_192;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    YoutubePage,
    YoutubeMedia,
    Source,
    Webhook,
}

#[derive(Clone)]
pub struct Http {
    client: Client,
    config: Arc<Network>,
    fixture: Option<url::Origin>,
    tun: bool,
    proxy: bool,
    #[cfg(feature = "youtube-fixture")]
    youtube_fixture: Option<Url>,
}

pub fn parse_url(input: &str) -> Result<Url> {
    if input.len() > MAX_URL_BYTES || input.bytes().any(|b| b.is_ascii_control()) {
        return Err(Error::invalid("Invalid or oversized URL"));
    }
    let parsed =
        Url::parse(input).map_err(|_| Error::invalid("Expected an absolute HTTP(S) URL"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(Error::invalid(
            "Expected HTTP(S) URL without user info or fragment",
        ));
    }
    Ok(parsed)
}

pub fn youtube_input_host(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some(
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be" | "music.youtube.com"
        )
    )
}

fn suffix_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn blocked() -> Error {
    Error::new(
        Code::BlockedDestination,
        "Destination is not allowed by the network policy",
    )
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && ((b == 0 && (c == 0 || c == 2)) || (b == 88 && c == 99) || b == 168))
        || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
        || (a == 203 && b == 0 && c == 113))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    // Limit to global-unicast space; excludes ULA, mapped IPv4 and NAT64.
    let [a, b, ..] = ip.segments();
    (0x2000..=0x3fff).contains(&a)
        && !(a == 0x2001 && (b <= 0x01ff || b == 0x0db8))
        && a != 0x2002
        && a != 0x3fff
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

struct PublicDns {
    outbound_bind: Option<IpAddr>,
}

fn public_answers(
    answers: impl Iterator<Item = SocketAddr>,
    bind: Option<IpAddr>,
) -> std::result::Result<Vec<SocketAddr>, DnsError> {
    let mut public = false;
    let usable: Vec<_> = answers
        .take(128)
        .filter(|address| {
            let ip = address.ip();
            if !public_ip(ip) {
                return false;
            }
            public = true;
            bind.is_none_or(|bind| bind.is_ipv4() == ip.is_ipv4())
        })
        .collect();
    if usable.is_empty() {
        return Err(if public {
            DnsError::AddressFamily
        } else {
            DnsError::Blocked
        });
    }
    Ok(usable)
}

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        let bind = self.outbound_bind;
        Box::pin(async move {
            let answers = tokio::net::lookup_host((name.as_str(), 0))
                .await
                .map_err(|_| DnsError::Lookup)?;
            let answers = public_answers(answers, bind)?;
            Ok(Box::new(answers.into_iter()) as Addrs)
        })
    }
}

impl Http {
    pub fn new(config: Network) -> Result<Self> {
        config.validate()?;
        let outbound_bind = config.outbound_bind()?;
        let proxy_url = config.proxy_url()?;
        if let Some(ip) = outbound_bind {
            // Validate that the requested address is usable locally without modifying
            // interface state or sending traffic. TCP connections also bind explicitly.
            UdpSocket::bind(SocketAddr::new(ip, 0)).map_err(|_| {
                Error::new(
                    Code::RouteUnavailable,
                    "The configured TUN address is not available on this computer",
                )
            })?;
        }
        let fixture = config
            .loopback_fixture_origin
            .as_deref()
            .map(parse_url)
            .transpose()?
            .map(|u| u.origin());
        let builder = Client::builder()
            .dns_resolver(Arc::new(PublicDns { outbound_bind }))
            .local_address(outbound_bind)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(Duration::from_secs(config.connect_timeout_seconds))
            .read_timeout(Duration::from_secs(config.read_timeout_seconds))
            .pool_max_idle_per_host(8)
            .user_agent(concat!("StreamForge/", env!("CARGO_PKG_VERSION")));
        let proxy = proxy_url.is_some();
        let builder = if let Some(endpoint) = proxy_url {
            let rule = reqwest::Proxy::https(endpoint)
                .map_err(|_| Error::invalid("Invalid local HTTP CONNECT proxy"))?;
            builder.https_only(true).proxy(rule)
        } else {
            builder
        };
        let client = builder.build().map_err(|_| Error::internal())?;
        Ok(Self {
            client,
            config: Arc::new(config),
            fixture,
            tun: outbound_bind.is_some(),
            proxy,
            #[cfg(feature = "youtube-fixture")]
            youtube_fixture: None,
        })
    }

    /// The test harness calls this directly; this is not a deserializable setting.
    #[cfg(feature = "youtube-fixture")]
    pub fn for_youtube_fixture(config: Network, origin: &str) -> Result<Self> {
        let mut http = Self::new(config)?;
        let url = parse_url(origin)?;
        if http.tun
            || http.proxy
            || url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || url.port().is_none()
            || url.path() != "/"
            || url.query().is_some()
        {
            return Err(Error::invalid(
                "YouTube test origin must be a loopback HTTP port",
            ));
        }
        http.youtube_fixture = Some(url);
        Ok(http)
    }

    pub fn youtube_page_url(&self, path: &str) -> Result<Url> {
        if !matches!(path, "/watch" | "/youtubei/v1/player") {
            return Err(Error::internal());
        }
        #[cfg(feature = "youtube-fixture")]
        if let Some(origin) = &self.youtube_fixture {
            return origin.join(path).map_err(|_| Error::internal());
        }
        parse_url(&format!("https://www.youtube.com{path}"))
    }

    pub fn validate_url(&self, url: &Url, scope: Scope) -> Result<()> {
        parse_url(url.as_str())?;
        if self.proxy && !matches!(scope, Scope::YoutubePage | Scope::YoutubeMedia) {
            return Err(Error::new(
                Code::BlockedDestination,
                "Local proxy mode is only for YouTube; turn it off for direct URLs or webhooks",
            ));
        }
        if scope == Scope::Source
            && self
                .fixture
                .as_ref()
                .is_some_and(|origin| *origin == url.origin())
        {
            return Ok(());
        }
        #[cfg(feature = "youtube-fixture")]
        if matches!(scope, Scope::YoutubePage | Scope::YoutubeMedia)
            && let Some(origin) = &self.youtube_fixture
        {
            return if origin.origin() == url.origin() {
                Ok(())
            } else {
                Err(blocked())
            };
        }
        let Some(Host::Domain(host)) = url.host() else {
            return Err(blocked());
        };
        let approved_port = match url.scheme() {
            "https" => url.port_or_known_default() == Some(443),
            "http" if scope == Scope::Source && self.config.allow_http => {
                url.port_or_known_default() == Some(80)
            }
            _ => false,
        };
        let approved_host = match scope {
            Scope::YoutubePage => host == "www.youtube.com",
            Scope::YoutubeMedia => {
                host == "www.youtube.com"
                    || suffix_domain(host, "googlevideo.com")
                    || suffix_domain(host, "ytimg.com")
                    || suffix_domain(host, "ggpht.com")
            }
            Scope::Source => self.config.source_hosts.iter().any(|h| h == host),
            Scope::Webhook => self.config.webhook_hosts.iter().any(|h| h == host),
        };
        if !approved_port || !approved_host {
            return Err(blocked());
        }
        Ok(())
    }

    pub async fn get(
        &self,
        mut url: Url,
        scope: Scope,
        headers: HeaderMap,
        token: &CancellationToken,
    ) -> Result<Response> {
        for i in 0..=self.config.max_redirects {
            self.validate_url(&url, scope)?;
            let response = self
                .send(Method::GET, url.clone(), headers.clone(), None, token)
                .await?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            if i == self.config.max_redirects {
                return Err(Error::new(
                    Code::UpstreamRejected,
                    "Too many upstream redirects",
                ));
            }
            let value = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::new(Code::UpstreamRejected, "Invalid upstream redirect"))?;
            let next = url.join(value).map_err(|_| blocked())?;
            if url.scheme() == "https" && next.scheme() != "https" {
                return Err(blocked());
            }
            if self.fixture.as_ref().is_some_and(|f| *f == url.origin())
                && next.origin() != url.origin()
            {
                return Err(blocked());
            }
            // A plain Range probe carries no origin-specific credential. Do not send
            // validators (or other headers) to a different origin, even an allowed CDN.
            if next.origin() != url.origin() && headers.keys().any(|name| name != RANGE) {
                return Err(blocked());
            }
            url = next;
        }
        Err(Error::internal())
    }

    pub async fn post_json(
        &self,
        url: Url,
        scope: Scope,
        headers: HeaderMap,
        body: &Value,
        token: &CancellationToken,
    ) -> Result<Response> {
        self.validate_url(&url, scope)?;
        // POST bodies are never forwarded to redirect destinations.
        self.send(Method::POST, url, headers, Some(body), token)
            .await
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        headers: HeaderMap,
        body: Option<&Value>,
        token: &CancellationToken,
    ) -> Result<Response> {
        let mut request = self
            .client
            .request(method, url)
            .headers(headers)
            .header(ACCEPT_ENCODING, "identity");
        if let Some(body) = body {
            request = request.json(body);
        }
        tokio::select! {
            biased;
            () = token.cancelled() => Err(Error::cancelled()),
            response = request.send() => response.map_err(|err| {
                let connect = err.is_connect();
                let mut error = Error::from_http(err);
                if connect && error.code == Code::UpstreamUnavailable {
                    if self.tun {
                        error.message = "Connection using the configured TUN address failed; check the active tunnel route and TLS".into();
                    } else if self.proxy {
                        error.message = "The local HTTP proxy could not establish the HTTPS tunnel; check that it is active and supports CONNECT".into();
                    }
                }
                error
            }),
        }
    }

    pub async fn get_bytes(
        &self,
        url: Url,
        scope: Scope,
        max_bytes: usize,
        token: &CancellationToken,
    ) -> Result<(Url, Vec<u8>)> {
        let response = self.get(url, scope, HeaderMap::new(), token).await?;
        let final_url = response.url().clone();
        let data = Self::read_bytes(response, scope, max_bytes, token).await?;
        Ok((final_url, data))
    }

    pub fn require_status(response: &Response, scope: Scope) -> Result<()> {
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(status_error(status, response.headers(), scope))
    }

    pub async fn read_bytes(
        mut response: Response,
        scope: Scope,
        max_bytes: usize,
        token: &CancellationToken,
    ) -> Result<Vec<u8>> {
        Self::require_status(&response, scope)?;
        if response
            .content_length()
            .is_some_and(|n| n > max_bytes as u64)
        {
            return Err(Error::limit(
                "Upstream response exceeds the metadata size limit",
            ));
        }
        let mut result = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                () = token.cancelled() => return Err(Error::cancelled()),
                chunk = response.chunk() => chunk.map_err(Error::from_http)?,
            };
            let Some(chunk) = chunk else { break };
            if chunk.len() > max_bytes.saturating_sub(result.len()) {
                return Err(Error::limit(
                    "Upstream response exceeds the metadata size limit",
                ));
            }
            result.extend_from_slice(&chunk);
        }
        Ok(result)
    }
}

fn retry_after(value: &str, now: SystemTime) -> Option<u64> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // An overflowing decimal value certainly exceeds the bounded retry window.
        return Some(value.parse().unwrap_or(u64::MAX));
    }
    let deadline = httpdate::parse_http_date(value).ok()?;
    let delay = deadline.duration_since(now).unwrap_or_default();
    Some(
        delay
            .as_secs()
            .saturating_add(u64::from(delay.subsec_nanos() != 0)),
    )
}

fn status_error(status: StatusCode, headers: &HeaderMap, scope: Scope) -> Error {
    let number = status.as_u16();
    let code = match (scope, number) {
        (Scope::YoutubeMedia, 403 | 404 | 410) => Code::LinksExpired,
        (_, 401 | 403 | 451) => Code::AccessRestricted,
        (_, 404 | 410) => Code::NotFound,
        (_, 408 | 504) => Code::Timeout,
        (_, 429) => Code::UpstreamRateLimited,
        (_, 500..=599) => Code::UpstreamUnavailable,
        _ => Code::UpstreamRejected,
    };
    let message = if code == Code::LinksExpired {
        format!("YouTube media address returned HTTP {number}; the link may have expired")
    } else {
        format!("Upstream returned HTTP {number}")
    };
    let mut error = Error::new(code, message);
    error.upstream_status = Some(number);
    if error.retryable {
        error.retry_after_seconds = headers
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| retry_after(v, SystemTime::now()));
        if error
            .retry_after_seconds
            .is_some_and(|s| s > MAX_RETRY_AFTER_SECONDS)
        {
            error.retryable = false;
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses_and_host_boundary() {
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "100.64.1.1",
            "10.1.3.8",
            "::ffff:8.8.8.8",
            "fe80::1",
            "2002::1",
            "fdf0::1",
            "2001:db8::1",
            "192.0.2.1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(public_ip("8.8.8.8".parse().unwrap()));
        assert!(public_ip("2606:4700::1111".parse().unwrap()));
        assert!(suffix_domain("x.googlevideo.com", "googlevideo.com"));
        assert!(!suffix_domain("notgooglevideo.com", "googlevideo.com"));
    }

    #[tokio::test]
    async fn exact_allowlists_and_ports() {
        let h = Http::new(Network {
            source_hosts: vec!["a.example.com".into()],
            ..Network::default()
        })
        .unwrap();
        let valid = |url| {
            h.validate_url(&parse_url(url).unwrap(), Scope::Source)
                .is_ok()
        };
        assert!(valid("https://a.example.com/file"));
        assert!(!valid("https://a.example.com.test/file"));
        assert!(!valid("https://a.example.com:8443/file"));
        assert!(!valid("https://127.0.0.1/file"));
        assert!(parse_url("https://name:pw@a.example.com").is_err());
    }
    #[test]
    fn status_and_retry_hint_respect_scope() {
        let mut headers = HeaderMap::new();
        let forbidden = StatusCode::FORBIDDEN;
        assert_eq!(
            status_error(forbidden, &headers, Scope::YoutubePage).code,
            Code::AccessRestricted
        );
        let media = status_error(forbidden, &headers, Scope::YoutubeMedia);
        assert_eq!(media.code, Code::LinksExpired);
        assert!(!media.retryable);
        headers.insert(RETRY_AFTER, "2".parse().unwrap());
        let throttled = status_error(StatusCode::TOO_MANY_REQUESTS, &headers, Scope::YoutubePage);
        assert_eq!(throttled.retry_after_seconds, Some(2));
        assert_eq!(
            throttled.retry_delay(Duration::from_millis(200)),
            Duration::from_secs(2)
        );
        headers.insert(RETRY_AFTER, "3600".parse().unwrap());
        assert!(
            !status_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &headers,
                Scope::YoutubeMedia
            )
            .retryable
        );
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let date = httpdate::fmt_http_date(now + Duration::from_secs(3));
        assert_eq!(retry_after(&date, now), Some(3));
    }

    #[test]
    fn tun_dns_never_falls_back_to_other_address_family_or_private_dns() {
        let answers =
            ["127.0.0.1:0", "[2606:4700::1111]:0", "8.8.8.8:0"].map(|s| s.parse().unwrap());
        let bind = "10.1.1.4".parse().unwrap();
        assert_eq!(
            public_answers(answers.into_iter(), Some(bind)).unwrap(),
            vec![answers[2]]
        );
        assert!(matches!(
            public_answers(answers[..2].iter().copied(), Some(bind)),
            Err(DnsError::AddressFamily)
        ));
        assert!(matches!(
            public_answers(answers[..1].iter().copied(), Some(bind)),
            Err(DnsError::Blocked)
        ));
    }

    #[tokio::test]
    async fn production_youtube_scopes_cannot_use_the_loopback_fixture() {
        let h = Http::new(Network {
            loopback_fixture_origin: Some("http://127.0.0.1:8111".into()),
            ..Network::default()
        })
        .unwrap();
        let url = parse_url("http://127.0.0.1:8111/watch").unwrap();
        assert!(h.validate_url(&url, Scope::Source).is_ok());
        assert!(h.validate_url(&url, Scope::YoutubePage).is_err());
        assert!(h.validate_url(&url, Scope::YoutubeMedia).is_err());
        assert_eq!(
            h.youtube_page_url("/watch").unwrap().as_str(),
            "https://www.youtube.com/watch"
        );
    }

    #[tokio::test]
    async fn proxy_uses_connect_and_rejects_non_youtube_scopes() {
        use crate::config::Egress;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let network = Network {
            egress: Egress::Proxy,
            http_proxy: Some(format!("http://{}", proxy.local_addr().unwrap())),
            source_hosts: vec!["a.example.test".into()],
            webhook_hosts: vec!["hooks.example.test".into()],
            connect_timeout_seconds: 2,
            ..Network::default()
        };
        let http = Http::new(network).unwrap();
        let direct = parse_url("https://a.example.test/file").unwrap();
        assert!(http.validate_url(&direct, Scope::Source).is_err());
        assert!(http.validate_url(&direct, Scope::YoutubeMedia).is_err());
        assert!(
            http.validate_url(
                &parse_url("https://hooks.example.test/callback").unwrap(),
                Scope::Webhook
            )
            .is_err()
        );
        assert!(
            http.validate_url(
                &parse_url("http://x.googlevideo.com/track").unwrap(),
                Scope::YoutubeMedia
            )
            .is_err()
        );
        let stub = async {
            let (mut socket, _) = proxy.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 4096 {
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"CONNECT www.youtube.com:443 HTTP/"));
            assert!(
                !String::from_utf8_lossy(&request)
                    .to_ascii_lowercase()
                    .contains("proxy-authorization")
            );
            socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };
        let token = CancellationToken::new();
        let send = http.get(
            http.youtube_page_url("/watch").unwrap(),
            Scope::YoutubePage,
            HeaderMap::new(),
            &token,
        );
        let (response, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(send, stub) })
                .await
                .unwrap();
        let error = response.expect_err("the local fixture rejects CONNECT");
        assert_eq!(error.code, Code::UpstreamUnavailable);
        assert!(error.message.contains("local HTTP proxy"));
    }
}
