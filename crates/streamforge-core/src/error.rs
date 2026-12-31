use serde::{Deserialize, Serialize};
use std::time::Duration;
use utoipa::ToSchema;

pub type Result<T> = std::result::Result<T, Error>;

// Longer server retry hints are reported, not ignored or retried early.
pub const MAX_RETRY_AFTER_SECONDS: u64 = 60;
pub const SABR_ONLY_REASON: &str = "sabr_only_protocol_not_supported";
pub const PROTECTED_STREAM_REASON: &str = "protected_stream";
pub const SIGNATURE_REQUIRED_REASON: &str = "signature_transformation_required";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedReason {
    SabrOnlyProtocolNotSupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    InvalidInput,
    Unauthorized,
    NotFound,
    Conflict,
    RateLimited,
    LimitExceeded,
    Unsupported,
    BlockedDestination,
    AccessRestricted,
    SignatureRequired,
    UpstreamRejected,
    LinksExpired,
    UpstreamUnavailable,
    UpstreamRateLimited,
    DnsUnavailable,
    RouteUnavailable,
    Timeout,
    Cancelled,
    ResourceChanged,
    MediaProcessing,
    Storage,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    SourceValidation,
    WatchFetch,
    PlayerParse,
    PlayerRequest,
    Selection,
    LinkRefresh,
    MediaFetch,
    Processing,
    Verification,
    Publish,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub code: Code,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_status: Option<u16>,
    // Only fixed, allowlisted playability diagnostics may be exposed here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_playability_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_playability_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<UnsupportedReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DnsError {
    #[error("System DNS lookup failed")]
    Lookup,
    #[error("DNS did not return a routable public address")]
    Blocked,
    #[error("DNS did not return a public address in the selected TUN address family")]
    AddressFamily,
}

impl Error {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: matches!(
                code,
                Code::UpstreamUnavailable | Code::UpstreamRateLimited | Code::Timeout
            ),
            stage: None,
            upstream_status: None,
            upstream_playability_status: None,
            upstream_playability_reason: None,
            unsupported_reason: None,
            retry_after_seconds: None,
        }
    }

    pub fn at(mut self, stage: Stage) -> Self {
        self.stage.get_or_insert(stage);
        self
    }

    pub fn retry_delay(&self, minimum: Duration) -> Duration {
        minimum.max(Duration::from_secs(
            self.retry_after_seconds
                .unwrap_or_default()
                .min(MAX_RETRY_AFTER_SECONDS),
        ))
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(Code::InvalidInput, message)
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(Code::Unsupported, message)
    }
    pub fn unsupported_sabr() -> Self {
        let mut error = Self::unsupported("YouTube supplied only the unsupported SABR protocol");
        error.unsupported_reason = Some(UnsupportedReason::SabrOnlyProtocolNotSupported);
        error
    }

    pub fn limit(message: impl Into<String>) -> Self {
        Self::new(Code::LimitExceeded, message)
    }
    pub fn cancelled() -> Self {
        Self::new(Code::Cancelled, "The operation was cancelled")
    }
    pub fn internal() -> Self {
        Self::new(Code::Internal, "Internal service error")
    }

    pub fn from_http(err: reqwest::Error) -> Self {
        // Never expose reqwest's text/URL: it can contain signed media query parameters.
        let mut cause = std::error::Error::source(&err);
        while let Some(error) = cause {
            if let Some(dns) = error.downcast_ref::<DnsError>() {
                return match dns {
                    DnsError::Lookup => Self::new(
                        Code::DnsUnavailable,
                        "System DNS could not resolve the upstream host; check network and VPN DNS",
                    ),
                    DnsError::Blocked => Self::new(
                        Code::BlockedDestination,
                        "Upstream DNS did not return an allowed public address",
                    ),
                    DnsError::AddressFamily => Self::new(
                        Code::RouteUnavailable,
                        "No upstream public address matches the configured TUN address family",
                    ),
                };
            }
            cause = error.source();
        }
        if err.is_timeout() {
            Self::new(Code::Timeout, "The upstream connection timed out")
        } else if err.is_connect() {
            Self::new(
                Code::UpstreamUnavailable,
                "The upstream connection could not be established; check network and TLS",
            )
        } else {
            Self::new(Code::UpstreamUnavailable, "The upstream transfer failed")
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::new(
            Code::Storage,
            format!("Filesystem operation failed ({:?})", err.kind()),
        )
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::internal()
    }
}
