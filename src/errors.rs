//! Error types for the Polymarket client
//!
//! This module defines all error types used throughout the client, designed
//! for clear error handling in trading environments where fast error recovery
//! is critical.

use reqwest::header::{HeaderMap, RETRY_AFTER};
use std::time::{Duration, SystemTime};
use thiserror::Error;

/// Main error type for the Polymarket client
#[derive(Error, Debug)]
pub enum PolyfillError {
    /// The market version cannot select a supported signing domain.
    #[error("Unsupported order protocol version: {0:?}")]
    UnsupportedProtocolVersion(String),

    /// Network-related errors (retryable)
    #[error("Network error: {message}")]
    Network {
        message: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    /// An HTTP reply that did not do what was asked, from REST, the relayer, an RPC node or a
    /// WebSocket upgrade. A `status` means the same whichever of them sent it.
    #[error("API error ({status}): {message}")]
    Api {
        status: u16,
        message: String,
        /// Delay the server asked for in a Retry-After header, measured from its arrival.
        retry_after: Option<Duration>,
    },

    /// The relayer may have accepted this write. Reconcile its outcome before resubmitting.
    #[error("Relayer submission outcome unknown for nonce {nonce}; reconcile before retrying")]
    IndeterminateSubmission {
        /// Safe transaction nonce used in the submitted request.
        nonce: String,
    },

    /// Authentication/authorization errors
    #[error("Auth error: {message}")]
    Auth {
        message: String,
        kind: AuthErrorKind,
    },

    /// Order-related errors
    #[error("Order error: {message}")]
    Order {
        message: String,
        kind: OrderErrorKind,
    },

    /// Market data errors
    #[error("Market data error: {message}")]
    MarketData {
        message: String,
        kind: MarketDataErrorKind,
    },

    /// Configuration errors
    #[error("Config error: {message}")]
    Config { message: String },

    /// Parsing/serialization errors
    #[error("Parse error: {message}")]
    Parse {
        message: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    /// The HTTP client's time limit passed while connecting, sending or reading the response.
    #[error("Timeout error: HTTP request timed out")]
    Timeout,

    /// WebSocket/streaming errors
    #[error("Stream error: {message}")]
    Stream {
        message: String,
        kind: StreamErrorKind,
    },

    /// Validation errors
    #[error("Validation error: {message}")]
    Validation { message: String },

    /// Internal errors (bugs)
    #[error("Internal error: {message}")]
    Internal {
        message: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
}

/// Authentication error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum AuthErrorKind {
    InvalidCredentials,
    SignatureError,
}

/// Order error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum OrderErrorKind {
    InvalidPrice,
    InvalidSize,
    SizeConstraint,
    /// The book lacks enough depth to fill the order, independent of wallet balance.
    InsufficientLiquidity,
}

/// Market data error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum MarketDataErrorKind {
    TokenNotFound,
}

/// Streaming error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum StreamErrorKind {
    /// The WebSocket handshake did not complete.
    ConnectionFailed,
    /// An established socket failed, closed or went silent, or no socket was open.
    ConnectionLost,
    /// The server rejected the subscription.
    SubscriptionFailed,
}

impl PolyfillError {
    /// Check if this error is retryable
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network { .. } | Self::Timeout => true,
            // Transient does not imply that replaying an unconfirmed write is safe.
            Self::Api { status, .. } => matches!(*status, 425 | 429 | 500..=599),
            Self::Stream { kind, .. } => match kind {
                StreamErrorKind::ConnectionFailed | StreamErrorKind::ConnectionLost => true,
                StreamErrorKind::SubscriptionFailed => false,
            },
            Self::IndeterminateSubmission { .. }
            | Self::UnsupportedProtocolVersion(_)
            | Self::Auth { .. }
            | Self::Order { .. }
            | Self::MarketData { .. }
            | Self::Config { .. }
            | Self::Parse { .. }
            | Self::Validation { .. }
            | Self::Internal { .. } => false,
        }
    }
}

/// Return the wait that a reply's `headers` ask for in Retry-After, measured from now.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, SystemTime::now())
}

/// Parse a Retry-After header `value` (delay seconds or an HTTP date) relative to `now`.
///
/// Oversized delays saturate so callers can reject them against their retry budget, and an
/// expired date means no wait. Returns `None` for malformed values.
fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        // Digit-only values can fail to parse only on overflow.
        return Some(value.parse().map_or(Duration::MAX, Duration::from_secs));
    }
    // All HTTP-date forms end in " HH:MM:SS GMT" or " HH:MM:SS YYYY".
    // httpdate 1.0.3 does not enforce the space before the RFC 850 clock.
    if value.rsplit(' ').nth(1)?.len() != "HH:MM:SS".len() {
        return None;
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

// Convenience constructors
impl PolyfillError {
    pub fn network<E: std::error::Error + Send + Sync + 'static>(
        message: impl Into<String>,
        source: E,
    ) -> Self {
        Self::Network {
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }

    pub fn api(status: u16, message: impl Into<String>) -> Self {
        Self::Api {
            status,
            message: message.into(),
            retry_after: None,
        }
    }

    /// Describe a refusing `response` by `message` instead of its body, which can echo
    /// credentials.
    pub(crate) fn rejection(response: &reqwest::Response, message: impl Into<String>) -> Self {
        Self::Api {
            status: response.status().as_u16(),
            message: message.into(),
            retry_after: retry_after(response.headers()),
        }
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::Auth {
            message: message.into(),
            kind: AuthErrorKind::InvalidCredentials,
        }
    }

    pub fn crypto(message: impl Into<String>) -> Self {
        Self::Auth {
            message: message.into(),
            kind: AuthErrorKind::SignatureError,
        }
    }

    pub fn order(message: impl Into<String>, kind: OrderErrorKind) -> Self {
        Self::Order {
            message: message.into(),
            kind,
        }
    }

    pub fn market_data(message: impl Into<String>, kind: MarketDataErrorKind) -> Self {
        Self::MarketData {
            message: message.into(),
            kind,
        }
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::Config {
            message: message.into(),
        }
    }

    pub fn parse(
        message: impl Into<String>,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self::Parse {
            message: message.into(),
            source,
        }
    }

    pub fn stream(message: impl Into<String>, kind: StreamErrorKind) -> Self {
        Self::Stream {
            message: message.into(),
            kind,
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation {
            message: message.into(),
        }
    }

    pub fn internal<E: std::error::Error + Send + Sync + 'static>(
        message: impl Into<String>,
        source: E,
    ) -> Self {
        Self::Internal {
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }
}

// Implement From for common external error types
impl From<reqwest::Error> for PolyfillError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            Self::Timeout
        } else if let Some(status) = err.status() {
            Self::api(
                status.as_u16(),
                status.canonical_reason().unwrap_or("HTTP request failed"),
            )
        } else if std::error::Error::source(&err).is_some_and(|e| e.is::<serde_json::Error>()) {
            // Serde may quote an echoed credential in the source, even without the URL.
            Self::parse("HTTP response decoding failed", None)
        } else if err.is_connect() || err.is_request() || err.is_body() || err.is_decode() {
            // Reqwest also reports a connection lost while reading the body as a decode error.
            Self::network("HTTP request failed", err.without_url())
        } else {
            PolyfillError::internal("Unexpected reqwest error", err)
        }
    }
}

impl From<serde_json::Error> for PolyfillError {
    fn from(err: serde_json::Error) -> Self {
        PolyfillError::Parse {
            message: format!("JSON parsing failed: {}", err),
            source: Some(Box::new(err)),
        }
    }
}

impl From<url::ParseError> for PolyfillError {
    fn from(err: url::ParseError) -> Self {
        PolyfillError::config(format!("Invalid URL: {}", err))
    }
}

/// Maps a failure of an established socket. The only remedy is a new socket, so every kind
/// is a lost connection. Handshake errors are sanitized in `transport` instead.
#[cfg(feature = "stream")]
impl From<tokio_tungstenite::tungstenite::Error> for PolyfillError {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        PolyfillError::stream(
            format!("WebSocket error: {err}"),
            StreamErrorKind::ConnectionLost,
        )
    }
}

/// Result type alias for convenience
pub type Result<T> = std::result::Result<T, PolyfillError>;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answer one request with `status`, then close the connection in the middle of the body.
    pub(crate) async fn cut_reply(listener: &TcpListener, status: u16) {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.read_exact(&mut [0; 1]).await.unwrap();
        let reply = format!("HTTP/1.1 {status} \r\nContent-Length: 500\r\n\r\n{{");
        socket.write_all(reply.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        // Closing with unread request bytes would reset the connection and drop the reply.
        tokio::io::copy(&mut socket, &mut tokio::io::sink())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn connection_lost_mid_body_is_a_retryable_network_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (error, ()) = tokio::join!(
            async {
                let response = reqwest::get(url).await.unwrap();
                PolyfillError::from(response.json::<u64>().await.unwrap_err())
            },
            cut_reply(&listener, 200)
        );
        assert!(matches!(error, PolyfillError::Network { .. }), "{error:?}");
        assert!(error.is_retryable());
    }

    #[test]
    fn retry_after_accepts_seconds_and_every_http_date_format() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        for hint in [
            "Wed, 01 Jan 2025 00:00:07 GMT",
            "Wednesday, 01-Jan-25 00:00:07 GMT",
            "Wed Jan  1 00:00:07 2025",
        ] {
            assert_eq!(parse_retry_after(hint, now), Some(Duration::from_secs(7)));
        }
        for (hint, expected) in [
            (" 7 ", Some(Duration::from_secs(7))),
            ("18446744073709551616", Some(Duration::MAX)),
            ("Tue, 31 Dec 2024 23:59:59 GMT", Some(Duration::ZERO)),
            ("", None),
            ("+7", None),
            ("18446744073709551616-sentinel", None),
            ("Wednesday, 01-Jan-31T00:00:00 GMT", None),
        ] {
            assert_eq!(parse_retry_after(hint, now), expected, "{hint}");
        }
    }

    #[tokio::test]
    async fn reqwest_status_and_decode_errors_have_distinct_retry_policies() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/")
            .with_status(503)
            .with_body(r#""credential-sentinel""#)
            .create_async()
            .await;
        let response = reqwest::get(server.url()).await.unwrap();

        let status = PolyfillError::from(response.error_for_status_ref().unwrap_err());
        assert!(matches!(status, PolyfillError::Api { status: 503, .. }));
        assert!(status.is_retryable());

        let decode = PolyfillError::from(response.json::<u64>().await.unwrap_err());
        assert!(matches!(decode, PolyfillError::Parse { source: None, .. }));
        assert!(!format!("{decode:?} {decode}").contains("credential-sentinel"));
        assert!(!decode.is_retryable());
    }
}
