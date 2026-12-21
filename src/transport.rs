//! WebSocket transport layer for connection lifecycle management
//!
//! This module provides a low-level transport abstraction that handles:
//! - Connection establishment
//! - Message sending/receiving with automatic ping/pong handling
//! - Reconnection with exponential backoff
//! - Connection statistics

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use futures::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::time::{Instant, Sleep};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use tracing::{debug, error, info, warn};

use crate::errors::{AuthErrorKind, PolyfillError, Result, StreamErrorKind};
use crate::stream::{ReconnectConfig, StreamStats};
use crate::types::SocketClose;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Reject credential writes when tungstenite would trace unmasked frames.
pub(crate) fn ensure_private_wire() -> Result<()> {
    check_wire_trace(|target| log::log_enabled!(target: target, log::Level::Trace))
}

fn check_wire_trace(enabled: impl Fn(&str) -> bool) -> Result<()> {
    if enabled("tungstenite::protocol") || enabled("tungstenite::protocol::frame") {
        return Err(PolyfillError::config(
            "Disable tungstenite protocol and frame TRACE logging before sending credentials",
        ));
    }
    Ok(())
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn retry_after(error: &WsError, now: SystemTime) -> Option<Duration> {
    let WsError::Http(response) = error else {
        return None;
    };
    if !matches!(response.status().as_u16(), 429 | 503) {
        return None;
    }
    let value = response.headers().get("retry-after")?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        // Digit-only values can fail to parse only on overflow. Keep the server floor.
        return Some(
            value
                .parse()
                .map(Duration::from_secs)
                .unwrap_or(Duration::MAX),
        );
    }
    crate::errors::parse_retry_date(value)?
        .duration_since(now)
        .ok()
}

// Never retain a server's response body, reason phrase, headers or the request URL.
fn handshake_error(error: WsError) -> PolyfillError {
    if let WsError::Http(response) = &error {
        let status = response.status().as_u16();
        let message = format!("WebSocket upgrade rejected (HTTP {status})");
        return match status {
            401 => PolyfillError::Auth {
                message,
                kind: AuthErrorKind::InvalidCredentials,
            },
            403 => PolyfillError::Auth {
                message,
                kind: AuthErrorKind::InsufficientPermissions,
            },
            429 | 503 => PolyfillError::RateLimit {
                message,
                retry_after: retry_after(&error, SystemTime::now()),
            },
            _ => PolyfillError::stream(message, StreamErrorKind::ConnectionFailed),
        };
    }
    PolyfillError::stream(
        "WebSocket connection failed",
        StreamErrorKind::ConnectionFailed,
    )
}

#[derive(Debug)]
struct PendingClose {
    peer: SocketClose,
    deadline: Pin<Box<Sleep>>,
}

impl PendingClose {
    fn new(peer: SocketClose) -> Self {
        Self {
            peer,
            deadline: Box::pin(tokio::time::sleep(CLOSE_TIMEOUT)),
        }
    }
}

// Keep ownership in the transport until the flush succeeds, fails or times out.
// Stream adapters can drop the receive future on every Pending poll.
async fn acknowledge_close(
    pending: &mut Option<PendingClose>,
    flush: impl Future<Output = std::result::Result<(), WsError>>,
) -> Option<SocketClose> {
    let deadline = &mut pending.as_mut()?.deadline;
    tokio::select! {
        biased;
        _ = flush => {},
        _ = deadline => {},
    }
    pending.take().map(|close| close.peer)
}

/// Raw message received from WebSocket
#[derive(Debug, Clone)]
pub enum RawMessage {
    /// Text message content
    Text(String),
    /// Binary message content
    Binary(Vec<u8>),
    /// Peer close frame, delivered once before end of stream.
    Close(SocketClose),
}

/// Low-level WebSocket transport handling connection lifecycle
///
/// Encapsulates connection management, message framing, ping/pong handling,
/// and reconnection logic. Exchange-specific streams wrap this transport
/// and implement their own message parsing and subscription logic.
#[derive(Debug)]
pub struct WsTransport {
    /// Active WebSocket connection
    connection: Option<WsStream>,
    /// Both the frame and the timer must survive cancellation of a pending `recv`.
    pending_close: Option<PendingClose>,
    /// WebSocket URL
    url: String,
    /// Connection statistics
    stats: StreamStats,
    /// Reconnection configuration
    reconnect_config: ReconnectConfig,
    /// Last activity time for staleness detection
    last_activity: Option<std::time::Instant>,
}

impl WsTransport {
    /// Create a new transport for the given URL
    pub fn new(url: &str) -> Self {
        Self {
            connection: None,
            pending_close: None,
            url: url.to_string(),
            stats: StreamStats {
                messages_received: 0,
                messages_sent: 0,
                errors: 0,
                last_message_time: None,
                connection_uptime: std::time::Duration::ZERO,
                reconnect_count: 0,
            },
            reconnect_config: ReconnectConfig::default(),
            last_activity: None,
        }
    }

    /// Set custom reconnection configuration
    pub fn with_reconnect_config(mut self, config: ReconnectConfig) -> Self {
        self.reconnect_config = config;
        self
    }

    /// Get the WebSocket URL
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Connect to the WebSocket server with default timeout from config
    pub async fn connect(&mut self) -> Result<()> {
        self.connect_with_timeout(self.reconnect_config.connect_timeout)
            .await
    }

    /// Connect within `timeout`. Returns an authentication error for HTTP 401/403,
    /// a retry hint for throttling or unavailability, or a connection error otherwise.
    pub async fn connect_with_timeout(&mut self, timeout: Duration) -> Result<()> {
        info!(?timeout, "Connecting to WebSocket");
        tokio::time::timeout(timeout, self.handshake())
            .await
            .map_err(|_| {
                PolyfillError::stream(
                    format!("WebSocket connection timed out after {timeout:?}"),
                    StreamErrorKind::ConnectionFailed,
                )
            })?
    }

    /// Connect under the caller's setup timeout, returning only sanitized upgrade errors.
    pub(crate) async fn handshake(&mut self) -> Result<()> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(&self.url)
            .await
            .map_err(handshake_error)?;
        self.pending_close = None;
        self.connection = Some(ws_stream);
        self.reset_activity();
        info!("Connected to WebSocket");
        Ok(())
    }

    /// Disconnect from the WebSocket server
    pub fn disconnect(&mut self) {
        self.pending_close = None;
        self.connection = None;
    }

    /// Return whether the socket is open for application messages.
    pub fn is_connected(&self) -> bool {
        self.connection.is_some() && !self.is_closing()
    }

    /// Return whether a peer close is awaiting acknowledgement and delivery by `recv`.
    pub(crate) fn is_closing(&self) -> bool {
        self.pending_close.is_some()
    }

    /// Send a serializable message
    pub async fn send<T: Serialize>(&mut self, message: &T) -> Result<()> {
        let text = serde_json::to_string(message).map_err(|e| {
            PolyfillError::parse(format!("Failed to serialize message: {}", e), None)
        })?;
        self.send_text(text).await
    }

    /// Send a raw text message
    pub async fn send_text(&mut self, text: String) -> Result<()> {
        if let Some(connection) = self.connection_mut() {
            let ws_message = WsMessage::Text(text);
            connection.send(ws_message).await.map_err(|e| {
                PolyfillError::stream(
                    format!("Failed to send message: {}", e),
                    StreamErrorKind::MessageCorrupted,
                )
            })?;
            self.stats.messages_sent += 1;
            Ok(())
        } else {
            Err(PolyfillError::stream(
                "Not connected",
                StreamErrorKind::ConnectionFailed,
            ))
        }
    }

    /// Send a ping message
    pub async fn ping(&mut self) -> Result<()> {
        if let Some(connection) = self.connection_mut() {
            connection
                .send(WsMessage::Ping(vec![]))
                .await
                .map_err(|e| {
                    PolyfillError::stream(
                        format!("Failed to send ping: {}", e),
                        StreamErrorKind::MessageCorrupted,
                    )
                })?;
            Ok(())
        } else {
            Err(PolyfillError::stream(
                "Not connected",
                StreamErrorKind::ConnectionFailed,
            ))
        }
    }

    /// Finish a peer-initiated close, even if a caller's receive timeout fired while
    /// flushing. A failed or blocked acknowledgement cannot replace the peer's close.
    pub(crate) async fn finish_close(&mut self) -> Option<SocketClose> {
        let connection = self.connection.as_mut()?;
        let close = acknowledge_close(&mut self.pending_close, connection.flush()).await?;
        self.connection = None;
        Some(close)
    }

    /// Receive the next message, handling ping/pong automatically. Cancelling and
    /// resuming this call does not lose a close or restart its acknowledgement timeout.
    ///
    /// Returns:
    /// - `Some(Ok(RawMessage))` for text, binary or peer close frames
    /// - `Some(Err(...))` on error
    /// - `None` on EOF or no connection
    pub async fn recv(&mut self) -> Option<Result<RawMessage>> {
        while !self.is_closing() {
            let connection = self.connection.as_mut()?;
            match connection.next().await {
                Some(Ok(WsMessage::Text(text))) => {
                    if text.is_empty() {
                        continue;
                    }
                    self.stats.messages_received += 1;
                    self.stats.last_message_time = Some(Utc::now());
                    self.reset_activity();
                    return Some(Ok(RawMessage::Text(text)));
                },
                Some(Ok(WsMessage::Binary(data))) => {
                    self.stats.messages_received += 1;
                    self.stats.last_message_time = Some(Utc::now());
                    self.reset_activity();
                    return Some(Ok(RawMessage::Binary(data)));
                },
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {
                    // Tungstenite queues a matching pong and flushes it on the next read.
                    debug!("Received WebSocket heartbeat");
                    self.reset_activity();
                },
                Some(Ok(WsMessage::Close(frame))) => {
                    let (code, reason) = match frame {
                        Some(frame) => (Some(frame.code.into()), frame.reason.into_owned()),
                        None => (None, String::new()),
                    };
                    self.pending_close = Some(PendingClose::new(SocketClose { code, reason }));
                },
                Some(Ok(WsMessage::Frame(_))) => {
                    continue;
                },
                Some(Err(e)) => {
                    self.stats.errors += 1;
                    return Some(Err(e.into()));
                },
                None => {
                    self.connection = None;
                    return None;
                },
            }
        }
        self.finish_close()
            .await
            .map(|close| Ok(RawMessage::Close(close)))
    }

    /// Reconnect with exponential backoff. HTTP 401/403 fail immediately; transient
    /// failures respect Retry-After. Exhaustion returns the final rate limit with
    /// its retry delay intact, or a connection error for other transient failures.
    /// If the retry deadline cannot be represented, return the triggering error.
    ///
    /// Streams should call this when they detect connection issues,
    /// then resubscribe to their topics after successful reconnection.
    pub async fn reconnect(&mut self) -> Result<()> {
        let mut delay = self.reconnect_config.base_delay;
        let mut retries = 0;

        self.disconnect();

        while retries < self.reconnect_config.max_retries {
            warn!("Attempting to reconnect (attempt {})", retries + 1);

            match self.connect().await {
                Ok(()) => {
                    info!("Successfully reconnected");
                    self.stats.reconnect_count += 1;
                    return Ok(());
                },
                Err(e @ PolyfillError::Auth { .. }) => return Err(e),
                Err(e) => {
                    error!("Reconnection attempt {} failed: {}", retries + 1, e);
                    retries += 1;

                    if retries < self.reconnect_config.max_retries {
                        let minimum = match e {
                            PolyfillError::RateLimit { retry_after, .. } => retry_after,
                            _ => None,
                        };
                        let wait = delay.max(minimum.unwrap_or_default());
                        let Some(deadline) = Instant::now().checked_add(wait) else {
                            return Err(e);
                        };
                        tokio::time::sleep_until(deadline).await;
                        delay = std::cmp::min(
                            delay.mul_f64(self.reconnect_config.backoff_multiplier),
                            self.reconnect_config.max_delay,
                        );
                    } else if matches!(e, PolyfillError::RateLimit { .. }) {
                        return Err(e);
                    }
                },
            }
        }

        Err(PolyfillError::stream(
            format!(
                "Failed to reconnect after {} attempts",
                self.reconnect_config.max_retries
            ),
            StreamErrorKind::ConnectionFailed,
        ))
    }

    /// Get connection statistics (immutable reference)
    pub fn stats(&self) -> &StreamStats {
        &self.stats
    }

    /// Get connection statistics (mutable reference)
    pub fn stats_mut(&mut self) -> &mut StreamStats {
        &mut self.stats
    }

    /// Get the reconnect configuration
    pub fn reconnect_config(&self) -> &ReconnectConfig {
        &self.reconnect_config
    }

    /// Check if the connection appears stale (no activity within the given threshold)
    pub fn is_stale(&self, threshold: std::time::Duration) -> bool {
        match self.last_activity {
            Some(last) => Instant::from_std(last).elapsed() > threshold,
            None => false, // No activity yet means we haven't connected
        }
    }

    /// Get last activity time
    pub fn last_activity(&self) -> Option<std::time::Instant> {
        self.last_activity
    }

    /// Reset last activity to now (useful after reconnection)
    pub fn reset_activity(&mut self) {
        self.last_activity = Some(Instant::now().into_std());
    }

    /// Get the open connection for polling, or `None` while closing or disconnected.
    ///
    /// This is needed for Stream trait implementations that need to poll
    /// the connection directly. Use with care - prefer `recv()` for most cases.
    pub fn connection_mut(&mut self) -> Option<&mut WsStream> {
        self.connection
            .as_mut()
            .filter(|_| self.pending_close.is_none())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn credential_writes_reject_protocol_and_frame_trace_only() {
        for target in ["tungstenite::protocol", "tungstenite::protocol::frame"] {
            assert!(check_wire_trace(|name| name == target).is_err());
        }
        assert!(check_wire_trace(|name| name == "unrelated").is_ok());
    }

    /// Force the next TCP write in this task to yield, independent of socket buffer sizes.
    pub(crate) async fn exhaust_budget() {
        while futures::poll!(std::pin::pin!(tokio::task::consume_budget())).is_ready() {}
    }

    /// Queue the acknowledgement for `peer` on a connected test transport. Poll the
    /// stream immediately, before yielding, to cancel a receive mid-flush.
    pub(crate) async fn backpressure_close(transport: &mut WsTransport, peer: SocketClose) {
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;

        let frame = peer.code.map(|code| CloseFrame {
            code: code.into(),
            reason: peer.reason.clone().into(),
        });
        let socket = transport.connection_mut().unwrap();
        std::future::poll_fn(|cx| socket.poll_ready_unpin(cx))
            .await
            .unwrap();
        exhaust_budget().await;
        socket.start_send_unpin(WsMessage::Close(frame)).unwrap();
        transport.pending_close = Some(PendingClose::new(peer));
    }

    /// Reject one local WebSocket upgrade with `status` and a Retry-After in seconds.
    pub(crate) async fn reject_upgrade(listener: &TcpListener, status: u16, delay: u64) {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
        }
        let response = format!(
            "HTTP/1.1 {status} untrusted\r\nRetry-After: {delay}\r\n\
             X-Private: untrusted\r\nContent-Length: 14\r\n\r\nuntrusted body"
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_or_failed_acknowledgement_preserves_the_close_and_original_deadline() {
        use std::future::{pending, ready};

        let peer = SocketClose {
            code: Some(4001),
            reason: "denied".into(),
        };
        let closing = || Some(PendingClose::new(peer.clone()));
        let mut state = closing();
        {
            let mut first = std::pin::pin!(acknowledge_close(&mut state, pending()));
            assert!(futures::poll!(&mut first).is_pending());
        }
        tokio::time::advance(CLOSE_TIMEOUT).await;
        let resumed = acknowledge_close(&mut state, pending());
        let close = tokio::time::timeout(CLOSE_TIMEOUT / 2, resumed)
            .await
            .unwrap();
        assert_eq!(close.as_ref(), Some(&peer));
        assert!(state.is_none());

        let mut state = closing();
        let failed = ready(Err(WsError::ConnectionClosed));
        assert_eq!(acknowledge_close(&mut state, failed).await, Some(peer));
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates_only_for_retryable_handshakes() {
        use tokio_tungstenite::tungstenite::http::Response;

        let now = httpdate::parse_http_date("Wed, 01 Jan 2025 00:00:00 GMT").unwrap();
        let delay = |status: u16, value: &str| {
            let response = Response::builder()
                .status(status)
                .header("Retry-After", value)
                .body(Some(b"untrusted response".to_vec()))
                .unwrap();
            retry_after(&WsError::Http(response), now)
        };
        assert_eq!(delay(429, "90"), Some(Duration::from_secs(90)));
        assert_eq!(delay(429, ""), None);
        assert_eq!(delay(429, "  "), None);
        assert_eq!(delay(429, "18446744073709551616"), Some(Duration::MAX));
        assert_eq!(delay(429, "18446744073709551616x"), None);
        for date in [
            "Wed, 01 Jan 2025 00:01:00 GMT",
            "Wednesday, 01-Jan-25 00:01:00 GMT",
            "Wed Jan  1 00:01:00 2025",
        ] {
            assert_eq!(delay(503, date), Some(Duration::from_secs(60)), "{date}");
        }
        assert_eq!(delay(403, "90"), None);
        assert_eq!(delay(503, "Tue, 31 Dec 2024 23:59:59 GMT"), None);
        assert_eq!(delay(503, "Wednesday, 01-Jan-25T00:01:00 GMT"), None);
        assert_eq!(delay(429, "-1"), None);
        assert_eq!(delay(429, "untrusted header"), None);
    }

    #[tokio::test]
    async fn peer_close_is_acknowledged_and_delivered_once() {
        use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()));
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            let frame = CloseFrame {
                code: CloseCode::Again,
                reason: "retry later".into(),
            };
            peer.close(Some(frame.clone())).await.unwrap();
            assert_eq!(
                peer.next().await.unwrap().unwrap(),
                WsMessage::Close(Some(frame))
            );
        };
        let client = async {
            transport.connect().await.unwrap();
            let Some(Ok(RawMessage::Close(close))) = transport.recv().await else {
                panic!("expected the peer close");
            };
            assert_eq!(close.code, Some(1013));
            assert_eq!(close.reason, "retry later");
            assert!(!transport.is_connected());
            assert!(transport.recv().await.is_none());
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reconnect_preserves_retry_after_on_the_last_attempt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()))
            .with_reconnect_config(ReconnectConfig {
                max_retries: 1,
                ..ReconnectConfig::default()
            });
        let (_, result) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(reject_upgrade(&listener, 429, 60), transport.reconnect())
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(PolyfillError::RateLimit {
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(60)
        ));
    }

    #[tokio::test]
    async fn reconnect_returns_rate_limit_when_the_deadline_cannot_be_represented() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()));
        let (_, result) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                reject_upgrade(&listener, 429, u64::MAX),
                transport.reconnect()
            )
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(PolyfillError::RateLimit {
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(u64::MAX)
        ));
    }

    #[tokio::test]
    async fn reconnect_stops_on_a_sanitized_upgrade_denial_after_a_transient_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()))
            .with_reconnect_config(ReconnectConfig {
                base_delay: Duration::ZERO,
                ..ReconnectConfig::default()
            });
        let server = async {
            reject_upgrade(&listener, 503, 0).await;
            reject_upgrade(&listener, 403, 0).await;
        };
        let client = async {
            let error = transport.reconnect().await.unwrap_err();
            assert!(!format!("{error:?}").contains("untrusted"));
            assert!(matches!(
                error,
                PolyfillError::Auth {
                    kind: AuthErrorKind::InsufficientPermissions,
                    ..
                }
            ));
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    #[test]
    fn test_transport_creation() {
        let transport = WsTransport::new("wss://example.com/ws");
        assert_eq!(transport.url(), "wss://example.com/ws");
        assert!(!transport.is_connected());
        assert_eq!(transport.stats().messages_received, 0);
    }

    #[test]
    fn test_reconnect_config() {
        let config = ReconnectConfig {
            max_retries: 10,
            base_delay: std::time::Duration::from_millis(500),
            max_delay: std::time::Duration::from_secs(30),
            backoff_multiplier: 1.5,
            connect_timeout: std::time::Duration::from_secs(10),
            heartbeat_timeout: std::time::Duration::from_secs(60),
        };

        let transport = WsTransport::new("wss://example.com/ws").with_reconnect_config(config);

        assert_eq!(transport.reconnect_config().max_retries, 10);
        assert_eq!(
            transport.reconnect_config().base_delay,
            std::time::Duration::from_millis(500)
        );
    }
}
