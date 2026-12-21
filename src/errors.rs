//! Error types for the Polymarket client
//!
//! This module defines all error types used throughout the client, designed
//! for clear error handling in trading environments where fast error recovery
//! is critical.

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

    /// API errors from Polymarket
    #[error("API error ({status}): {message}")]
    Api {
        status: u16,
        message: String,
        error_code: Option<String>,
        /// Original Retry-After header (delay seconds or HTTP date), if provided.
        retry_after: Option<String>,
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

    /// Timeout errors
    #[error("Timeout error: operation timed out after {duration:?}")]
    Timeout {
        duration: Duration,
        operation: String,
    },

    /// Rate limiting errors
    #[error("Rate limit exceeded: {message}")]
    RateLimit {
        message: String,
        retry_after: Option<Duration>,
    },

    /// WebSocket/streaming errors
    #[error("Stream error: {message}")]
    Stream {
        message: String,
        kind: StreamErrorKind,
    },

    /// Validation errors
    #[error("Validation error: {message}")]
    Validation {
        message: String,
        field: Option<String>,
    },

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
    ExpiredCredentials,
    InsufficientPermissions,
    SignatureError,
    NonceError,
}

/// Order error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum OrderErrorKind {
    InvalidPrice,
    InvalidSize,
    InsufficientBalance,
    MarketClosed,
    DuplicateOrder,
    OrderNotFound,
    CancellationFailed,
    ExecutionFailed,
    SizeConstraint,
    PriceConstraint,
    /// The book lacks enough depth to fill the order, independent of wallet balance.
    InsufficientLiquidity,
}

/// Market data error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum MarketDataErrorKind {
    TokenNotFound,
    MarketNotFound,
    StaleData,
    IncompleteData,
    BookUnavailable,
}

/// Streaming error subcategories
#[derive(Debug, Clone, PartialEq)]
pub enum StreamErrorKind {
    ConnectionFailed,
    ConnectionLost,
    SubscriptionFailed,
    MessageCorrupted,
    Reconnecting,
}

impl PolyfillError {
    /// Check if this error is retryable
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network { .. } | Self::Timeout { .. } | Self::RateLimit { .. } => true,
            // Transient does not imply that replaying an unconfirmed write is safe.
            Self::Api { status, .. } => matches!(*status, 425 | 429 | 500..=599),
            Self::Stream { kind, .. } => matches!(
                kind,
                StreamErrorKind::ConnectionLost | StreamErrorKind::Reconnecting
            ),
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

    /// Return the suggested delay, saturating oversized Retry-After values so callers
    /// can reject them against their retry budget rather than ignoring the hint.
    pub fn retry_delay(&self) -> Option<Duration> {
        match self {
            PolyfillError::Network { .. } => Some(Duration::from_millis(100)),
            PolyfillError::Api { retry_after, .. } => {
                let hint = retry_after.as_deref()?.trim();
                match hint.parse::<u64>() {
                    Ok(seconds) => Some(Duration::from_secs(seconds)),
                    Err(err) if err.kind() == &std::num::IntErrorKind::PosOverflow => {
                        Some(Duration::MAX)
                    },
                    Err(_) => retry_date_delay(hint, SystemTime::now()),
                }
            },
            PolyfillError::Timeout { .. } => Some(Duration::from_millis(50)),
            PolyfillError::RateLimit { retry_after, .. } => {
                retry_after.or(Some(Duration::from_secs(1)))
            },
            PolyfillError::Stream { .. } => Some(Duration::from_millis(250)),
            Self::IndeterminateSubmission { .. }
            | Self::UnsupportedProtocolVersion(_)
            | Self::Auth { .. }
            | Self::Order { .. }
            | Self::MarketData { .. }
            | Self::Config { .. }
            | Self::Parse { .. }
            | Self::Validation { .. }
            | Self::Internal { .. } => None,
        }
    }

    /// Check if this is a critical error that should stop trading
    pub fn is_critical(&self) -> bool {
        match self {
            Self::IndeterminateSubmission { .. }
            | Self::Auth { .. }
            | Self::Config { .. }
            | Self::Internal { .. } => true,
            Self::Order { kind, .. } => matches!(kind, OrderErrorKind::InsufficientBalance),
            Self::UnsupportedProtocolVersion(_)
            | Self::Network { .. }
            | Self::Api { .. }
            | Self::MarketData { .. }
            | Self::Parse { .. }
            | Self::Timeout { .. }
            | Self::RateLimit { .. }
            | Self::Stream { .. }
            | Self::Validation { .. } => false,
        }
    }

    /// Get error category for metrics
    pub fn category(&self) -> &'static str {
        match self {
            PolyfillError::Network { .. } => "network",
            PolyfillError::Api { .. } => "api",
            PolyfillError::IndeterminateSubmission { .. } => "indeterminate_submission",
            PolyfillError::Auth { .. } => "auth",
            PolyfillError::Order { .. } => "order",
            PolyfillError::MarketData { .. } => "market_data",
            PolyfillError::Config { .. } => "config",
            PolyfillError::Parse { .. } => "parse",
            PolyfillError::Timeout { .. } => "timeout",
            PolyfillError::RateLimit { .. } => "rate_limit",
            PolyfillError::Stream { .. } => "stream",
            PolyfillError::Validation { .. } | PolyfillError::UnsupportedProtocolVersion(_) => {
                "validation"
            },
            PolyfillError::Internal { .. } => "internal",
        }
    }
}

/// Parse a trimmed Retry-After HTTP date, returning `None` for malformed values.
pub(crate) fn parse_retry_date(hint: &str) -> Option<SystemTime> {
    // All HTTP-date forms end in " HH:MM:SS GMT" or " HH:MM:SS YYYY".
    // httpdate 1.0.3 does not enforce the space before the RFC 850 clock.
    if hint.rsplit(' ').nth(1)?.len() != "HH:MM:SS".len() {
        return None;
    }
    httpdate::parse_http_date(hint).ok()
}

fn retry_date_delay(hint: &str, now: SystemTime) -> Option<Duration> {
    let date = parse_retry_date(hint)?;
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
            error_code: None,
            retry_after: None,
        }
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::Auth {
            message: message.into(),
            kind: AuthErrorKind::SignatureError,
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

    pub fn timeout(duration: Duration, operation: impl Into<String>) -> Self {
        Self::Timeout {
            duration,
            operation: operation.into(),
        }
    }

    pub fn rate_limit(message: impl Into<String>) -> Self {
        Self::RateLimit {
            message: message.into(),
            retry_after: None,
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
            field: None,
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

    pub fn internal_simple(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
            source: None,
        }
    }
}

// Implement From for common external error types
impl From<reqwest::Error> for PolyfillError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            PolyfillError::Timeout {
                duration: Duration::from_secs(30), // default timeout
                operation: "HTTP request".to_string(),
            }
        } else if let Some(status) = err.status() {
            Self::api(
                status.as_u16(),
                status.canonical_reason().unwrap_or("HTTP request failed"),
            )
        } else if err.is_decode() {
            // Serde may quote an echoed credential in the source, even without the URL.
            Self::parse("HTTP response decoding failed", None)
        } else if err.is_connect() || err.is_request() || err.is_body() {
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

#[cfg(feature = "stream")]
impl From<tokio_tungstenite::tungstenite::Error> for PolyfillError {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        use tokio_tungstenite::tungstenite::Error as WsError;

        let kind = match &err {
            WsError::ConnectionClosed | WsError::AlreadyClosed => StreamErrorKind::ConnectionLost,
            WsError::Io(_) => StreamErrorKind::ConnectionFailed,
            WsError::Protocol(_) => StreamErrorKind::MessageCorrupted,
            _ => StreamErrorKind::ConnectionFailed,
        };

        PolyfillError::stream(format!("WebSocket error: {}", err), kind)
    }
}

// Manual Clone implementation since Box<dyn Error> doesn't implement Clone
impl Clone for PolyfillError {
    fn clone(&self) -> Self {
        match self {
            Self::UnsupportedProtocolVersion(version) => {
                Self::UnsupportedProtocolVersion(version.clone())
            },
            PolyfillError::Network { message, source: _ } => PolyfillError::Network {
                message: message.clone(),
                source: None,
            },
            PolyfillError::Api {
                status,
                message,
                error_code,
                retry_after,
            } => PolyfillError::Api {
                status: *status,
                message: message.clone(),
                error_code: error_code.clone(),
                retry_after: retry_after.clone(),
            },
            Self::IndeterminateSubmission { nonce } => Self::IndeterminateSubmission {
                nonce: nonce.clone(),
            },
            PolyfillError::Auth { message, kind } => PolyfillError::Auth {
                message: message.clone(),
                kind: kind.clone(),
            },
            PolyfillError::Order { message, kind } => PolyfillError::Order {
                message: message.clone(),
                kind: kind.clone(),
            },
            PolyfillError::MarketData { message, kind } => PolyfillError::MarketData {
                message: message.clone(),
                kind: kind.clone(),
            },
            PolyfillError::Config { message } => PolyfillError::Config {
                message: message.clone(),
            },
            PolyfillError::Parse { message, source: _ } => PolyfillError::Parse {
                message: message.clone(),
                source: None,
            },
            PolyfillError::Timeout {
                duration,
                operation,
            } => PolyfillError::Timeout {
                duration: *duration,
                operation: operation.clone(),
            },
            PolyfillError::RateLimit {
                message,
                retry_after,
            } => PolyfillError::RateLimit {
                message: message.clone(),
                retry_after: *retry_after,
            },
            PolyfillError::Stream { message, kind } => PolyfillError::Stream {
                message: message.clone(),
                kind: kind.clone(),
            },
            PolyfillError::Validation { message, field } => PolyfillError::Validation {
                message: message.clone(),
                field: field.clone(),
            },
            PolyfillError::Internal { message, source: _ } => PolyfillError::Internal {
                message: message.clone(),
                source: None,
            },
        }
    }
}

/// Result type alias for convenience
pub type Result<T> = std::result::Result<T, PolyfillError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_dates_accept_all_http_formats_and_clamp_expired_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        for hint in [
            "Wed, 01 Jan 2025 00:00:07 GMT",
            "Wednesday, 01-Jan-25 00:00:07 GMT",
            "Wed Jan  1 00:00:07 2025",
        ] {
            assert_eq!(retry_date_delay(hint, now), Some(Duration::from_secs(7)));
        }
        assert_eq!(
            retry_date_delay("Tue, 31 Dec 2024 23:59:59 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_date_delay("invalid", now), None);
        assert_eq!(
            retry_date_delay("Wednesday, 01-Jan-31T00:00:00 GMT", now),
            None
        );
    }

    #[test]
    fn retry_seconds_preserve_the_server_floor_even_on_overflow() {
        for (hint, expected) in [
            (" 7 ", Duration::from_secs(7)),
            ("18446744073709551616", Duration::MAX),
        ] {
            let err = PolyfillError::Api {
                status: 429,
                message: String::new(),
                error_code: None,
                retry_after: Some(hint.to_owned()),
            };
            assert_eq!(err.retry_delay(), Some(expected));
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

    #[test]
    fn insufficient_balance_still_stops_trading() {
        let error = PolyfillError::order("Insufficient funds", OrderErrorKind::InsufficientBalance);
        assert!(error.is_critical());
    }

    #[test]
    fn uncertain_submissions_require_reconciliation_instead_of_retry() {
        let err = PolyfillError::IndeterminateSubmission {
            nonce: "42".to_owned(),
        };
        assert!(err.is_critical());
        assert!(!err.is_retryable());
        assert_eq!(err.retry_delay(), None);
        assert_eq!(err.category(), "indeterminate_submission");
        assert!(matches!(
            err.clone(),
            PolyfillError::IndeterminateSubmission { nonce } if nonce == "42"
        ));
    }
}
