//! WebSocket transport layer for connection lifecycle management
//!
//! This module provides a low-level transport abstraction that handles:
//! - Connection establishment
//! - Message sending/receiving with automatic ping/pong handling
//! - Reconnection with exponential backoff
//! - Connection statistics

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::Utc;
use futures::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::time::{Instant, Sleep};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use tracing::{debug, error, info, warn};

use crate::errors::{retry_after, PolyfillError, Result, StreamErrorKind};
use crate::stream::{ReconnectConfig, StreamStats};
use crate::types::SocketClose;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

// Never retain a server's response body, reason phrase, headers or the request URL.
fn handshake_error(error: WsError) -> PolyfillError {
    let message = match error {
        WsError::Http(response) => {
            return PolyfillError::Api {
                status: response.status().as_u16(),
                message: "WebSocket upgrade rejected".into(),
                retry_after: retry_after(response.headers()),
            }
        },
        // These hold text from the OS or the TLS library. The others can quote the URL or reply.
        WsError::Io(_) | WsError::Tls(_) => format!("WebSocket connection failed: {error}"),
        _ => "WebSocket connection failed".into(),
    };
    PolyfillError::stream(message, StreamErrorKind::ConnectionFailed)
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
///
/// Once the handshake has succeeded, every socket failure is a
/// [`StreamErrorKind::ConnectionLost`], whether it surfaces while sending or receiving.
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
    /// Handshake time of the latest connection, until `reconnect` has judged its lifetime.
    connected_at: Option<Instant>,
    /// Wait before the next reconnect attempt. It outlives each connection, so a server that
    /// accepts and then closes is not retried in a tight loop.
    backoff: Duration,
    /// End of the backoff that `reconnect` is waiting for, so a cancelled call can resume it.
    backoff_ends: Option<Instant>,
    /// Latest Retry-After deadline since the last successful handshake. Only that clears it, so
    /// no later failure can make `reconnect` ignore the server's wait.
    retry_at: Option<Instant>,
}

impl WsTransport {
    /// Create a new transport for the given URL
    pub fn new(url: &str) -> Self {
        Self {
            connection: None,
            pending_close: None,
            url: url.to_string(),
            stats: StreamStats::default(),
            reconnect_config: ReconnectConfig::default(),
            last_activity: None,
            connected_at: None,
            backoff: Duration::ZERO,
            backoff_ends: None,
            retry_at: None,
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

    /// Connect within `timeout`.
    ///
    /// # Errors
    /// * `Api` with the status and any Retry-After if the server rejects the upgrade.
    /// * `ConnectionFailed` otherwise. It names the cause of an I/O or TLS failure.
    pub async fn connect_with_timeout(&mut self, timeout: Duration) -> Result<()> {
        info!(?timeout, "Connecting to WebSocket");
        let result = tokio::time::timeout(timeout, self.handshake())
            .await
            .unwrap_or_else(|_| {
                Err(PolyfillError::stream(
                    format!("WebSocket connection timed out after {timeout:?}"),
                    StreamErrorKind::ConnectionFailed,
                ))
            });
        if let Err(PolyfillError::Api {
            retry_after: Some(wait),
            ..
        }) = &result
        {
            // `None` sorts before every deadline.
            self.retry_at = self.retry_at.max(Instant::now().checked_add(*wait));
        }
        result
    }

    /// Connect under the caller's setup timeout, returning only sanitized upgrade errors.
    pub(crate) async fn handshake(&mut self) -> Result<()> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(&self.url)
            .await
            .map_err(handshake_error)?;
        self.pending_close = None;
        self.connection = Some(ws_stream);
        self.connected_at = Some(Instant::now());
        self.backoff_ends = None;
        self.retry_at = None;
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

    /// Send `message` as JSON text. Use [`Self::send_private`] if it contains credentials.
    ///
    /// # Errors
    /// Returns `Parse` if `message` cannot be serialized, or `ConnectionLost` if the write
    /// fails or no socket is open.
    pub async fn send<T: Serialize>(&mut self, message: &T) -> Result<()> {
        let text = serde_json::to_string(message).map_err(|e| {
            PolyfillError::parse(format!("Failed to serialize message: {}", e), None)
        })?;
        self.send_text(text).await
    }

    /// Send a `message` that contains credentials, such as a USER channel subscription.
    ///
    /// Tungstenite logs each outgoing frame before masking it, at `TRACE` on the targets
    /// `tungstenite::protocol` and `tungstenite::protocol::frame`. This checks both on every
    /// call, because log filters can change while a socket is open.
    ///
    /// # Errors
    /// Returns `Config` without sending anything if either target is logged at `TRACE`.
    /// Retrying cannot succeed until the filter changes. Otherwise returns the same errors as
    /// [`Self::send`].
    pub async fn send_private<T: Serialize>(&mut self, message: &T) -> Result<()> {
        // `log_enabled!` asks the installed logger, including tracing's bridge for `log`.
        let traced = ["tungstenite::protocol", "tungstenite::protocol::frame"]
            .into_iter()
            .any(|target| log::log_enabled!(target: target, log::Level::Trace));
        if traced {
            return Err(PolyfillError::config(
                "Disable tungstenite protocol and frame TRACE logging before sending credentials",
            ));
        }
        self.send(message).await
    }

    /// Send a raw text message.
    ///
    /// # Errors
    /// Returns `ConnectionLost` if the write fails or no socket is open.
    pub async fn send_text(&mut self, text: String) -> Result<()> {
        self.write(WsMessage::Text(text)).await?;
        self.stats.messages_sent += 1;
        Ok(())
    }

    /// Send a control ping.
    ///
    /// # Errors
    /// Returns `ConnectionLost` if the write fails or no socket is open.
    pub async fn ping(&mut self) -> Result<()> {
        self.write(WsMessage::Ping(vec![])).await
    }

    async fn write(&mut self, message: WsMessage) -> Result<()> {
        let Some(connection) = self.connection_mut() else {
            return Err(PolyfillError::stream(
                "Not connected",
                StreamErrorKind::ConnectionLost,
            ));
        };
        Ok(connection.send(message).await?)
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
            let message = match self.connection.as_mut()?.next().await {
                Some(Ok(WsMessage::Text(text))) if text.is_empty() => continue,
                Some(Ok(WsMessage::Text(text))) => RawMessage::Text(text),
                Some(Ok(WsMessage::Binary(data))) => RawMessage::Binary(data),
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {
                    // Tungstenite queues a matching pong and flushes it on the next read.
                    debug!("Received WebSocket heartbeat");
                    self.reset_activity();
                    continue;
                },
                Some(Ok(WsMessage::Close(frame))) => {
                    let (code, reason) = match frame {
                        Some(frame) => (Some(frame.code.into()), frame.reason.into_owned()),
                        None => (None, String::new()),
                    };
                    self.pending_close = Some(PendingClose::new(SocketClose { code, reason }));
                    break;
                },
                Some(Ok(WsMessage::Frame(_))) => continue,
                Some(Err(e)) => {
                    self.stats.errors += 1;
                    return Some(Err(e.into()));
                },
                None => {
                    self.connection = None;
                    return None;
                },
            };
            self.stats.messages_received += 1;
            self.stats.last_message_time = Some(Utc::now());
            self.reset_activity();
            return Some(Ok(message));
        }
        self.finish_close()
            .await
            .map(|close| Ok(RawMessage::Close(close)))
    }

    /// Replace the socket, making up to `max_retries` attempts. Call this after any connection
    /// failure, then resubscribe. A refused upgrade is retried whatever its status, because the
    /// request sends no credentials of its own. If your URL carries a token, stop at a 401 or 403
    /// from [`Self::connect`] instead of calling this.
    ///
    /// Each attempt first waits for the longer of the backoff and the server's Retry-After, even
    /// if an earlier `connect` or `reconnect` received it. The backoff starts at zero, then goes
    /// from `base_delay` up to `max_delay`. It carries over between calls and resets only once a
    /// connection has outlived `heartbeat_timeout`. Cancelling this call does not shorten a wait:
    /// the next call resumes it.
    ///
    /// # Errors
    /// The [`Self::connect`] error from the last attempt once attempts run out, or earlier if its
    /// Retry-After is too long to schedule.
    pub async fn reconnect(&mut self) -> Result<()> {
        self.disconnect();
        if self
            .connected_at
            .take()
            .is_some_and(|start| start.elapsed() > self.reconnect_config.heartbeat_timeout)
        {
            self.backoff = Duration::ZERO;
        }

        let mut failure = PolyfillError::stream(
            "Reconnection is disabled: max_retries is 0",
            StreamErrorKind::ConnectionFailed,
        );
        for attempt in 1..=self.reconnect_config.max_retries {
            let Some(backoff_ends) = self
                .backoff_ends
                .or_else(|| Instant::now().checked_add(self.backoff))
            else {
                return Err(failure);
            };
            self.backoff_ends = Some(backoff_ends);
            let deadline = self
                .retry_at
                .map_or(backoff_ends, |at| at.max(backoff_ends));
            tokio::time::sleep_until(deadline).await;
            self.backoff_ends = None;
            self.backoff = if self.backoff.is_zero() {
                self.reconnect_config.base_delay
            } else {
                self.backoff
                    .mul_f64(self.reconnect_config.backoff_multiplier)
                    .min(self.reconnect_config.max_delay)
            };

            warn!(attempt, "Attempting to reconnect");
            match self.connect().await {
                Ok(()) => {
                    info!("Successfully reconnected");
                    self.stats.reconnect_count += 1;
                    return Ok(());
                },
                Err(error) => {
                    let retry_after = match &error {
                        PolyfillError::Api { retry_after, .. } => *retry_after,
                        _ => None,
                    };
                    error!(
                        attempt,
                        ?retry_after,
                        "Reconnection attempt failed: {error}"
                    );
                    if retry_after.is_some_and(|wait| Instant::now().checked_add(wait).is_none()) {
                        return Err(error);
                    }
                    failure = error;
                },
            }
        }
        Err(failure)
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

    /// Get the open connection, or `None` while closing or disconnected.
    fn connection_mut(&mut self) -> Option<&mut WsStream> {
        self.connection
            .as_mut()
            .filter(|_| self.pending_close.is_none())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::future::{pending, ready};
    use std::sync::{Arc, LazyLock, Mutex, Once};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::http::Response;
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    use tokio_tungstenite::{accept_async, WebSocketStream};

    thread_local! {
        static TRACED: Cell<Option<&'static str>> = const { Cell::new(None) };
    }

    struct ThreadLogger;

    impl log::Log for ThreadLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            TRACED.get() == Some(metadata.target())
        }

        fn log(&self, _record: &log::Record<'_>) {}

        fn flush(&self) {}
    }

    /// Enables TRACE for one log target on the current test's thread until dropped.
    pub(crate) struct WireTrace;

    impl WireTrace {
        pub(crate) fn enable(target: &'static str) -> Self {
            static INSTALL: Once = Once::new();
            INSTALL.call_once(|| {
                log::set_logger(&ThreadLogger).expect("no other test installs a logger");
                log::set_max_level(log::LevelFilter::Trace);
            });
            TRACED.set(Some(target));
            Self
        }
    }

    impl Drop for WireTrace {
        fn drop(&mut self) {
            TRACED.set(None);
        }
    }

    #[tokio::test]
    async fn credential_writes_reject_protocol_and_frame_trace_only() {
        // Without a socket, a write that passes the check fails with ConnectionLost.
        let mut transport = WsTransport::new("ws://unused.invalid");
        for target in ["tungstenite::protocol", "tungstenite::protocol::frame"] {
            let _trace = WireTrace::enable(target);
            assert!(matches!(
                transport.send_private(&"credentials").await,
                Err(PolyfillError::Config { .. })
            ));
        }
        let _trace = WireTrace::enable("unrelated");
        assert!(matches!(
            transport.send_private(&"credentials").await,
            Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            })
        ));
    }

    /// Force the next TCP write in this task to yield, independent of socket buffer sizes.
    pub(crate) async fn exhaust_budget() {
        while futures::poll!(std::pin::pin!(tokio::task::consume_budget())).is_ready() {}
    }

    /// Queue the acknowledgement for `peer` on a connected test transport. Poll the
    /// stream immediately, before yielding, to cancel a receive mid-flush.
    pub(crate) async fn backpressure_close(transport: &mut WsTransport, peer: SocketClose) {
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

    /// Accept one local WebSocket connection.
    pub(crate) async fn accept(listener: &TcpListener) -> WebSocketStream<TcpStream> {
        let (socket, _) = listener.accept().await.unwrap();
        accept_async(socket).await.unwrap()
    }

    /// Run both sides to completion within three seconds and return the client's result.
    pub(crate) async fn run<T>(
        server: impl Future<Output = ()>,
        client: impl Future<Output = T>,
    ) -> T {
        let both = async { tokio::join!(server, client).1 };
        tokio::time::timeout(Duration::from_secs(3), both)
            .await
            .unwrap()
    }

    /// Accept one local connection and drop it without answering the upgrade.
    async fn drop_upgrade(listener: &TcpListener) {
        listener.accept().await.unwrap();
    }

    /// Reject one local WebSocket upgrade with `status` and a Retry-After in seconds, then wait
    /// until the client has consumed the rejection and dropped its socket.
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
        // The client may reset the connection instead of closing it.
        let _ = tokio::io::copy(&mut socket, &mut tokio::io::sink()).await;
    }

    /// Text of the events logged on this thread until it is dropped.
    pub(crate) struct Logs {
        text: Arc<Mutex<Vec<u8>>>,
        _guard: tracing::dispatcher::DefaultGuard,
    }

    impl Logs {
        pub(crate) fn capture() -> Self {
            struct Writer(Arc<Mutex<Vec<u8>>>);

            impl std::io::Write for Writer {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                    Ok(bytes.len())
                }

                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }

            // While only one dispatcher exists, tracing asks the thread that first reaches a call
            // site whether to log it, and caches that answer for every thread. Without this
            // second one, a parallel test that logs the same event would disable it here.
            static SECOND: LazyLock<tracing::Dispatch> = LazyLock::new(|| {
                let discard = tracing_subscriber::fmt().with_writer(std::io::sink);
                tracing::Dispatch::new(discard.finish())
            });
            LazyLock::force(&SECOND);

            let text = Arc::default();
            let shared = Arc::clone(&text);
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || Writer(Arc::clone(&shared)))
                .finish();
            Self {
                text,
                _guard: tracing::subscriber::set_default(subscriber),
            }
        }

        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.text.lock().unwrap().clone()).unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_or_failed_acknowledgement_preserves_the_close_and_original_deadline() {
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
    fn rejected_upgrades_keep_their_status_and_a_valid_retry_after() {
        for status in [401, 403, 404, 429, 503] {
            for (value, expected) in [("90", Some(Duration::from_secs(90))), ("untrusted", None)] {
                let response = Response::builder()
                    .status(status)
                    .header("Retry-After", value)
                    .body(Some(b"untrusted response".to_vec()))
                    .unwrap();
                let error = handshake_error(WsError::Http(response));
                assert!(!format!("{error:?}").contains("untrusted"));
                assert!(matches!(
                    error,
                    PolyfillError::Api { status: actual, retry_after, .. }
                        if actual == status && retry_after == expected
                ));
            }
        }
    }

    #[tokio::test]
    async fn failed_handshakes_name_io_and_tls_causes_but_not_the_url_or_reply() {
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let error = handshake_error(WsError::Io(refused));
        assert!(error.to_string().contains("connection refused"), "{error}");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        for (scheme, names_cause) in [("wss", true), ("ws", false)] {
            let mut transport = WsTransport::new(&format!("{scheme}://{address}/private"));
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.read_exact(&mut [0; 1]).await.unwrap();
                socket.write_all(b"private reply\r\n\r\n").await.unwrap();
            };
            let error = run(server, transport.connect()).await.unwrap_err();
            let text = error.to_string();
            assert!(!text.contains("private"), "{text}");
            assert_eq!(text.contains("connection failed: "), names_cause, "{text}");
            assert!(matches!(
                error,
                PolyfillError::Stream {
                    kind: StreamErrorKind::ConnectionFailed,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn peer_close_is_acknowledged_and_delivered_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()));
        let server = async {
            let mut peer = accept(&listener).await;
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
        run(server, client).await;
    }

    #[tokio::test]
    async fn reconnect_logs_and_preserves_retry_after_on_the_last_attempt() {
        let logs = Logs::capture();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()))
            .with_reconnect_config(ReconnectConfig {
                max_retries: 1,
                ..ReconnectConfig::default()
            });
        let result = run(reject_upgrade(&listener, 429, 60), transport.reconnect()).await;
        assert!(matches!(
            result,
            Err(PolyfillError::Api {
                status: 429,
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(60)
        ));
        let text = logs.text();
        assert!(text.contains("(429)"), "{text}");
        assert!(text.contains("retry_after=Some(60s)"), "{text}");
    }

    #[tokio::test]
    async fn reconnect_waits_for_a_retry_after_from_any_earlier_call() {
        for call in [
            "connect",
            "second connect",
            "finished reconnect",
            "cancelled reconnect",
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let mut transport = WsTransport::new(&url);
            let server = reject_upgrade(&listener, 429, 60);
            match call {
                "connect" => assert!(run(server, transport.connect()).await.is_err()),
                // A failure without a hint must not erase the earlier one.
                "second connect" => {
                    assert!(run(server, transport.connect()).await.is_err());
                    let dropped = drop_upgrade(&listener);
                    assert!(run(dropped, transport.connect()).await.is_err());
                },
                "finished reconnect" => {
                    transport.reconnect_config.max_retries = 1;
                    assert!(run(server, transport.reconnect()).await.is_err());
                },
                // Cancel once the client has consumed the rejection and started its wait.
                _ => tokio::select! {
                    result = transport.reconnect() => panic!("{call} ended early: {result:?}"),
                    () = server => {},
                },
            }

            tokio::time::pause();
            for wait in [1, 58] {
                tokio::select! {
                    result = transport.reconnect() => panic!("{call}, then ended: {result:?}"),
                    _ = listener.accept() => panic!("{call}, then retried too early"),
                    () = tokio::time::sleep(Duration::from_secs(wait)) => {},
                }
            }
            tokio::time::advance(Duration::from_secs(2)).await;
            tokio::time::resume();
            let accepted = async {
                accept(&listener).await;
            };
            run(accepted, transport.reconnect()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn reconnect_returns_the_rejection_when_its_retry_cannot_be_scheduled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()));
        let server = reject_upgrade(&listener, 429, u64::MAX);
        let result = run(server, transport.reconnect()).await;
        assert!(matches!(
            result,
            Err(PolyfillError::Api {
                status: 429,
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(u64::MAX)
        ));
    }

    #[tokio::test]
    async fn an_old_backoff_does_not_outlive_a_healthy_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()));
        let accepted = || async {
            accept(&listener).await;
        };
        // Start a backoff that outlasts the healthy connection, then cancel it.
        transport.backoff = Duration::from_secs(300);
        assert!(futures::poll!(std::pin::pin!(transport.reconnect())).is_pending());
        run(accepted(), transport.connect()).await.unwrap();

        tokio::time::pause();
        let healthy = transport.reconnect_config.heartbeat_timeout + Duration::from_secs(1);
        tokio::time::advance(healthy).await;
        tokio::time::resume();
        let dropped = drop_upgrade(&listener);
        assert!(run(dropped, transport.connect()).await.is_err());
        run(accepted(), transport.reconnect()).await.unwrap();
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
