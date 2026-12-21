//! Async streaming functionality for Polymarket client
//!
//! This module provides high-performance streaming capabilities for
//! real-time market data and order updates.

use crate::errors::{PolyfillError, Result};
use crate::transport::{RawMessage, WsTransport};
use crate::types::*;
use chrono::Utc;
use futures::{Future, SinkExt, Stream};
use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, Interval, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Trait for market data streams
pub trait MarketStream: Stream<Item = Result<StreamMessage>> + Send + Sync {
    /// Check if the stream is connected
    fn is_connected(&self) -> bool;

    /// Get connection statistics
    fn get_stats(&self) -> StreamStats;
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum MarketRequest<'a> {
    Open {
        assets_ids: &'a [String],
        custom_feature_enabled: bool,
        initial_dump: bool,
        r#type: &'static str,
    },
    Update {
        assets_ids: &'a [String],
        operation: &'static str,
    },
}

#[derive(serde::Deserialize)]
struct MarketEnvelope {
    error: Option<serde::de::IgnoredAny>,
    success: Option<bool>,
    r#type: Option<String>,
    #[serde(flatten)]
    data: BookMessage,
}

impl MarketEnvelope {
    fn into_event(self) -> Result<BookMessage> {
        if self.error.is_some()
            || self.success == Some(false)
            || [self.r#type.as_deref(), self.data.event_type.as_deref()]
                .into_iter()
                .flatten()
                .any(|kind| kind.eq_ignore_ascii_case("error"))
        {
            return Err(PolyfillError::stream(
                "Market subscription rejected",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        Ok(self.data)
    }
}

#[derive(Debug)]
enum Channel {
    User(Interval, std::vec::IntoIter<Result<StreamMessage>>),
    Market(Interval),
}

fn heartbeat_timer() -> Interval {
    let period = Duration::from_secs(10);
    let mut timer = tokio::time::interval_at(Instant::now() + period, period);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    timer
}

#[derive(Debug)]
enum AssetState {
    Initial,
    Added,
    Resolved,
}

/// WebSocket-based market stream implementation
///
/// Pass the complete CLOB URL to [`Self::new`]. Keep polling the stream to drive
/// text PING every ten seconds, independently of incoming data and control frames.
/// On heartbeat failure, poll through any decoded events to receive the error
/// before changing subscriptions.
/// A peer close produces one [`StreamMessage::Closed`] followed by EOF. Callers
/// own retry/backoff: 1013 is retryable, and 1000 is retryable unless the peer
/// explicitly reports all subscribed assets resolved or every tracked asset has
/// a `market_resolved` event. An all-resolved close can race an addition, so
/// each asset added or re-added after opening needs its own resolution event.
/// Unread data may predate the addition. While acknowledging a peer close, changes
/// are rejected until the stream delivers `Closed`.
/// Going away, server failures (1011–1013) and empty close frames also suggest
/// retry; other codes require review.
pub struct WebSocketStream {
    /// WebSocket transport
    transport: WsTransport,
    /// Authentication credentials
    auth: Option<WssAuth>,
    /// Unsubscribing the last ID does not change the socket's protocol.
    channel: Option<Channel>,
    /// Current market subscriptions on this socket.
    assets: HashMap<String, AssetState>,
    pending: std::vec::IntoIter<Result<BookMessage>>,
    heartbeat_error: Option<PolyfillError>,
}

impl std::fmt::Debug for WebSocketStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The transport may still hold a USER close with echoed credentials.
        f.debug_struct("WebSocketStream")
            .field("connected", &self.is_connected())
            .field("assets", &self.assets)
            .finish_non_exhaustive()
    }
}

/// Stream statistics
#[derive(Debug, Clone)]
pub struct StreamStats {
    pub messages_received: u64,
    pub messages_sent: u64,
    pub errors: u64,
    pub last_message_time: Option<chrono::DateTime<Utc>>,
    pub connection_uptime: std::time::Duration,
    pub reconnect_count: u32,
}

/// Reconnection configuration
#[derive(Debug, Clone)]
pub struct ReconnectConfig {
    pub max_retries: u32,
    pub base_delay: std::time::Duration,
    pub max_delay: std::time::Duration,
    pub backoff_multiplier: f64,
    /// Timeout for initial connection attempts (default: 10 seconds)
    pub connect_timeout: std::time::Duration,
    /// Staleness threshold - trigger reconnect if no activity within this duration (default: 60 seconds)
    pub heartbeat_timeout: std::time::Duration,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            max_retries: 5,
            base_delay: std::time::Duration::from_secs(1),
            max_delay: std::time::Duration::from_secs(60),
            backoff_multiplier: 2.0,
            connect_timeout: std::time::Duration::from_secs(10),
            heartbeat_timeout: std::time::Duration::from_secs(60),
        }
    }
}

/// Result of a successful reconnection attempt
pub struct ReconnectResult {
    /// New connected transport
    pub transport: WsTransport,
}

/// Type alias for the boxed reconnection future
type ReconnectFuture = Pin<Box<dyn Future<Output = Result<ReconnectResult>> + Send>>;

/// Connection state for resilient streams
pub enum ConnectionState {
    /// Connected and receiving messages
    Connected,
    /// Reconnection in progress
    Reconnecting(ReconnectFuture),
    /// Permanently failed after max retries
    Failed,
}

impl WebSocketStream {
    /// Create a new WebSocket stream
    pub fn new(url: &str) -> Self {
        Self {
            transport: WsTransport::new(url),
            auth: None,
            channel: None,
            assets: HashMap::new(),
            pending: Default::default(),
            heartbeat_error: None,
        }
    }

    fn disconnect(&mut self) {
        self.transport.disconnect();
        self.channel = None;
        self.pending = Default::default();
        self.assets.clear();
    }

    fn ensure_not_closing(&self) -> Result<()> {
        if self.transport.is_closing() || self.heartbeat_error.is_some() {
            return Err(PolyfillError::stream(
                "Poll the pending close or heartbeat failure before changing subscriptions",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        Ok(())
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        self.ensure_not_closing()?;
        if !self.transport.is_connected() {
            self.disconnect();
            self.transport.connect().await?;
        }
        Ok(())
    }

    async fn send(&mut self, request: &impl serde::Serialize) -> Result<()> {
        // The sink may buffer the frame before its flush yields. If the caller
        // drops this future, no later heartbeat may flush an uncommitted request.
        struct SubscriptionWrite<'a> {
            stream: &'a mut WebSocketStream,
            committed: bool,
        }

        impl Drop for SubscriptionWrite<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    self.stream.disconnect();
                }
            }
        }

        let mut write = SubscriptionWrite {
            stream: self,
            committed: false,
        };
        write.stream.transport.send(request).await?;
        write.committed = true;
        Ok(())
    }

    /// Set authentication credentials
    pub fn with_auth(mut self, auth: WssAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Send an authenticated user subscription. Returns a connection or subscription
    /// error for unsupported channels, unsafe wire logging, mixed or closing sockets,
    /// or failed writes.
    /// Canceling an in-flight write disconnects the socket.
    pub async fn subscribe_async(&mut self, subscription: WssSubscription) -> Result<()> {
        if subscription.channel_type != "USER" || matches!(self.channel, Some(Channel::Market(_))) {
            return Err(PolyfillError::stream(
                "Use a separate public orderbook connection for market data",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        self.ensure_connected().await?;
        crate::transport::ensure_private_wire()?;
        if self.channel.is_none() {
            self.channel = Some(Channel::User(heartbeat_timer(), Default::default()));
        }
        self.send(&subscription).await
    }

    /// Subscribe to USER orders and trades for the given condition IDs.
    ///
    /// Returns an error if credentials are missing or the subscription cannot be sent.
    /// Poll the stream for peer rejections, malformed messages and ordered USER events.
    pub async fn subscribe_user_channel(&mut self, markets: Vec<String>) -> Result<()> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| PolyfillError::auth("No authentication provided for WebSocket"))?
            .clone();

        let subscription = WssSubscription {
            auth,
            markets: Some(markets),
            asset_ids: None,
            channel_type: "USER".to_string(),
        };

        self.subscribe_async(subscription).await
    }

    /// Subscribe to quotes for `asset_ids` without authentication.
    /// `initial_dump` requests opening snapshots. Subsequent additions always receive
    /// snapshots, regardless of this option. Returns an error for empty input, a
    /// closing socket, a socket used for user data, connection failure or send failure.
    /// Canceling an in-flight write disconnects the socket. On a new connection,
    /// resubscribe to the full set of desired assets.
    ///
    /// Use with `wss://ws-subscriptions-clob.polymarket.com/ws/market`
    ///
    /// # Example
    /// ```rust,no_run
    /// use polyfill_rs::WebSocketStream;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut stream = WebSocketStream::new("wss://ws-subscriptions-clob.polymarket.com/ws/market");
    /// stream.subscribe_public_orderbook(vec!["token_id".into()], false).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe_public_orderbook(
        &mut self,
        asset_ids: Vec<String>,
        initial_dump: bool,
    ) -> Result<()> {
        if asset_ids.is_empty() || matches!(self.channel, Some(Channel::User(..))) {
            return Err(PolyfillError::stream(
                "A market subscription requires assets and a dedicated connection",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        self.ensure_connected().await?;
        let updating = self.channel.is_some();
        let message = if updating {
            MarketRequest::Update {
                assets_ids: &asset_ids,
                operation: "subscribe",
            }
        } else {
            self.channel = Some(Channel::Market(heartbeat_timer()));
            MarketRequest::Open {
                assets_ids: &asset_ids,
                custom_feature_enabled: true,
                initial_dump,
                r#type: "market",
            }
        };
        self.send(&message).await?;
        for id in asset_ids {
            self.assets.entry(id).or_insert(if updating {
                AssetState::Added
            } else {
                AssetState::Initial
            });
        }
        Ok(())
    }

    /// Remove only `ids` (public asset IDs or USER condition IDs).
    /// Returns an error without a subscription, while closing, for empty input or on send failure.
    /// Canceling an in-flight write disconnects the socket.
    pub async fn unsubscribe_async(&mut self, ids: &[String]) -> Result<()> {
        self.ensure_not_closing()?;
        if ids.is_empty() || self.channel.is_none() {
            return Err(PolyfillError::stream(
                "Unsubscribe requires an active channel and IDs",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        if matches!(self.channel, Some(Channel::User(..))) {
            #[derive(serde::Serialize)]
            struct UserUpdate<'a> {
                markets: &'a [String],
                operation: &'static str,
            }
            return self
                .send(&UserUpdate {
                    markets: ids,
                    operation: "unsubscribe",
                })
                .await;
        }
        self.send(&MarketRequest::Update {
            assets_ids: ids,
            operation: "unsubscribe",
        })
        .await?;
        for id in ids {
            self.assets.remove(id);
        }
        Ok(())
    }

    fn all_assets_resolved(&self, reason: &str) -> bool {
        let peer_resolved_all = reason.eq_ignore_ascii_case("all subscribed assets resolved");
        !self.assets.is_empty()
            && self.assets.values().all(|state| match state {
                AssetState::Initial => peer_resolved_all,
                AssetState::Added => false,
                AssetState::Resolved => true,
            })
    }

    fn close_disposition(&self, close: &SocketClose) -> CloseDisposition {
        match close.code {
            Some(1000) if self.all_assets_resolved(&close.reason) => CloseDisposition::Resolved,
            Some(1000 | 1001 | 1011 | 1012 | 1013) | None => CloseDisposition::Retry,
            Some(_) => CloseDisposition::Review,
        }
    }

    fn observe_market_event(&mut self, data: &BookMessage) {
        if data.event_type.as_deref() == Some("market_resolved") {
            for id in &data.assets_ids {
                if let Some(state) = self.assets.get_mut(id) {
                    *state = AssetState::Resolved;
                }
            }
        }
    }

    fn poll_heartbeat(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let (Some(Channel::Market(timer) | Channel::User(timer, _)), Some(socket)) =
            (&mut self.channel, self.transport.connection_mut())
        else {
            return Poll::Ready(Ok(()));
        };
        // The socket retains buffered writes and registers a wake on backpressure.
        // Leave the tick due and let poll_next continue reading in the meantime.
        if socket.poll_flush_unpin(cx)?.is_pending() || socket.poll_ready_unpin(cx)?.is_pending() {
            return Poll::Ready(Ok(()));
        }
        if timer.poll_tick(cx).is_ready() {
            socket.start_send_unpin(WsMessage::Text("PING".into()))?;
            let _ = socket.poll_flush_unpin(cx)?;
            self.transport.stats_mut().messages_sent += 1;
            // Retry any pending flush and arm the next tick even on an idle connection.
            cx.waker().wake_by_ref();
        }
        Poll::Ready(Ok(()))
    }
}

fn invalid_user_message() -> PolyfillError {
    // Neither serde diagnostics nor server error text are safe to echo on this channel.
    PolyfillError::stream(
        "Invalid USER WebSocket message",
        crate::errors::StreamErrorKind::MessageCorrupted,
    )
}

fn user_event(value: serde_json::Value) -> Result<StreamMessage> {
    let event_type = value.get("event_type");
    let message_type = value.get("type");
    if value.get("error").is_some_and(|error| !error.is_null())
        || value.get("success").and_then(|v| v.as_bool()) == Some(false)
        || [event_type, message_type]
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .any(|kind| kind.eq_ignore_ascii_case("error"))
    {
        return Err(PolyfillError::stream(
            "USER subscription rejected",
            crate::errors::StreamErrorKind::SubscriptionFailed,
        ));
    }

    match event_type
        .or(message_type)
        .and_then(serde_json::Value::as_str)
    {
        Some("order") if event_type.is_some() => {
            serde_json::from_value(value).map(|data| StreamMessage::UserOrderUpdate { data })
        },
        Some("trade") if event_type.is_some() => {
            serde_json::from_value(value).map(|data| StreamMessage::UserTrade { data })
        },
        Some("heartbeat") => {
            let timestamp = match value.get("timestamp") {
                None => Utc::now(),
                Some(serde_json::Value::String(s)) => {
                    s.parse().map_err(|_| invalid_user_message())?
                },
                Some(time) => time
                    .as_i64()
                    .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                    .ok_or_else(invalid_user_message)?,
            };
            return Ok(StreamMessage::Heartbeat { timestamp });
        },
        Some(
            "user_order_update" | "user_trade" | "order_update" | "trade" | "book_update"
            | "market_book_update" | "market_trade",
        ) if event_type.is_none() => serde_json::from_value(value),
        _ => return Err(invalid_user_message()),
    }
    .map_err(|_| invalid_user_message())
}

fn user_frame(
    bytes: &[u8],
    pending: &mut std::vec::IntoIter<Result<StreamMessage>>,
) -> Option<Result<StreamMessage>> {
    if bytes == b"PONG" {
        return Some(Ok(StreamMessage::Heartbeat {
            timestamp: Utc::now(),
        }));
    }
    match serde_json::from_slice(bytes) {
        Ok(serde_json::Value::Array(batch)) => {
            let mut events = batch.into_iter().map(user_event);
            let first = events.next();
            *pending = events.collect::<Vec<_>>().into_iter();
            first
        },
        Ok(value) => Some(user_event(value)),
        Err(_) => Some(Err(invalid_user_message())),
    }
}

impl Stream for WebSocketStream {
    type Item = Result<StreamMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Err(error) = std::task::ready!(self.poll_heartbeat(cx)) {
                // Stop writes immediately, but deliver the entire decoded frame first.
                self.transport.disconnect();
                self.heartbeat_error = Some(error);
            }
            if let Some(Channel::User(_, pending)) = &mut self.channel {
                if let Some(event) = pending.next() {
                    return Poll::Ready(Some(event));
                }
            }
            if let Some(data) = self.pending.next() {
                return Poll::Ready(Some(data.map(|data| StreamMessage::Market { data })));
            }
            if let Some(error) = self.heartbeat_error.take() {
                self.disconnect();
                return Poll::Ready(Some(Err(error)));
            }
            let received = {
                let mut recv = std::pin::pin!(self.transport.recv());
                std::task::ready!(recv.as_mut().poll(cx))
            };
            let message = match received {
                Some(Ok(message)) => message,
                Some(Err(error)) => {
                    self.disconnect();
                    return Poll::Ready(Some(Err(error)));
                },
                None => {
                    self.disconnect();
                    return Poll::Ready(None);
                },
            };
            if let Some(Channel::User(_, pending)) = &mut self.channel {
                let bytes = match &message {
                    RawMessage::Text(text) => Some(text.as_bytes()),
                    RawMessage::Binary(bytes) => Some(bytes.as_slice()),
                    RawMessage::Close(_) => None,
                };
                if let Some(bytes) = bytes {
                    if let Some(event) = user_frame(bytes, pending) {
                        return Poll::Ready(Some(event));
                    }
                    continue;
                }
            }
            match message {
                RawMessage::Close(mut close) => {
                    if matches!(self.channel, Some(Channel::User(..))) {
                        close.reason.clear();
                    }
                    let disposition = self.close_disposition(&close);
                    self.disconnect();
                    return Poll::Ready(Some(Ok(StreamMessage::Closed { close, disposition })));
                },
                RawMessage::Text(text) if text == "PONG" => continue,
                RawMessage::Text(text) => {
                    if text.trim_start().starts_with('[') {
                        let batch: Vec<&serde_json::value::RawValue> = serde_json::from_str(&text)?;
                        // Observe the whole frame now: queued events cannot confirm
                        // a subscription added between polls of the same batch.
                        self.pending = batch
                            .into_iter()
                            .map(|raw| {
                                serde_json::from_str::<MarketEnvelope>(raw.get())?.into_event()
                            })
                            .inspect(|event| {
                                if let Ok(data) = event {
                                    self.observe_market_event(data);
                                }
                            })
                            .collect::<Vec<_>>()
                            .into_iter();
                        continue;
                    }
                    let data = serde_json::from_str::<MarketEnvelope>(&text)?.into_event()?;
                    self.observe_market_event(&data);
                    return Poll::Ready(Some(Ok(StreamMessage::Market { data })));
                },
                RawMessage::Binary(_) => continue,
            }
        }
    }
}

impl MarketStream for WebSocketStream {
    fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    fn get_stats(&self) -> StreamStats {
        self.transport.stats().clone()
    }
}

// ============================================================================
// PUBLIC ORDERBOOK TYPES (wss://ws-subscriptions-clob.polymarket.com/ws/market)
// ============================================================================

/// Book update message from public orderbook WebSocket
///
/// `event_type` identifies snapshots (`book`), deltas (`price_change`),
/// `tick_size_change` and lifecycle events. Prices and sizes remain wire
/// strings so consumers can parse decimals without fixed-point truncation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BookMessage {
    /// Publisher generation. Compare sequence values only within one epoch.
    pub epoch: Option<String>,
    /// Last change included in this snapshot; zero is a valid position.
    pub seq: Option<u64>,
    /// Exact tick strings for `tick_size_change`.
    pub old_tick_size: Option<String>,
    pub new_tick_size: Option<String>,
    /// Outcomes affected by a market lifecycle event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets_ids: Vec<String>,
    /// Asset ID (for snapshot messages)
    pub asset_id: Option<String>,
    /// Market ID (for delta messages) - used when asset_id is not present
    pub market: Option<String>,
    pub event_type: Option<String>,
    pub hash: Option<String>,
    pub timestamp: Option<String>,
    /// Bids (snapshot)
    pub bids: Option<Vec<BookLevel>>,
    /// Asks (snapshot)
    pub asks: Option<Vec<BookLevel>>,
    /// Price changes, also accepted under the legacy wire name `changes`.
    #[serde(alias = "changes")]
    pub price_changes: Option<Vec<BookChange>>,
}

/// Price level in orderbook
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BookLevel {
    pub price: String,
    pub size: String,
}

/// Orderbook change (delta update)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BookChange {
    /// Generation and sequence belong to this entry, not its enclosing message.
    pub epoch: Option<String>,
    pub seq: Option<u64>,
    /// May be empty even for sequenced changes.
    pub hash: Option<String>,
    /// Asset ID (for price_changes format)
    pub asset_id: Option<String>,
    pub side: String,
    pub price: String,
    pub size: String,
}

/// Mock stream for testing
#[derive(Debug)]
pub struct MockStream {
    messages: Vec<Result<StreamMessage>>,
    index: usize,
    connected: bool,
}

impl Default for MockStream {
    fn default() -> Self {
        Self::new()
    }
}

impl MockStream {
    pub fn new() -> Self {
        Self {
            messages: Vec::new(),
            index: 0,
            connected: true,
        }
    }

    pub fn add_message(&mut self, message: StreamMessage) {
        self.messages.push(Ok(message));
    }

    pub fn add_error(&mut self, error: PolyfillError) {
        self.messages.push(Err(error));
    }

    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }
}

impl Stream for MockStream {
    type Item = Result<StreamMessage>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.index >= self.messages.len() {
            Poll::Ready(None)
        } else {
            let message = self.messages[self.index].clone();
            self.index += 1;
            Poll::Ready(Some(message))
        }
    }
}

impl MarketStream for MockStream {
    fn is_connected(&self) -> bool {
        self.connected
    }

    fn get_stats(&self) -> StreamStats {
        StreamStats {
            messages_received: self.messages.len() as u64,
            messages_sent: 0,
            errors: self.messages.iter().filter(|m| m.is_err()).count() as u64,
            last_message_time: None,
            connection_uptime: std::time::Duration::ZERO,
            reconnect_count: 0,
        }
    }
}

/// Stream manager for handling multiple streams
#[allow(dead_code)]
pub struct StreamManager {
    streams: Vec<Box<dyn MarketStream>>,
    message_tx: mpsc::UnboundedSender<StreamMessage>,
    message_rx: mpsc::UnboundedReceiver<StreamMessage>,
}

impl Default for StreamManager {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamManager {
    pub fn new() -> Self {
        let (message_tx, message_rx) = mpsc::unbounded_channel();

        Self {
            streams: Vec::new(),
            message_tx,
            message_rx,
        }
    }

    pub fn add_stream(&mut self, stream: Box<dyn MarketStream>) {
        self.streams.push(stream);
    }

    pub fn get_message_receiver(&mut self) -> mpsc::UnboundedReceiver<StreamMessage> {
        // Note: UnboundedReceiver doesn't implement Clone
        // In a real implementation, you'd want to use a different approach
        // For now, we'll return a dummy receiver
        let (_, rx) = mpsc::unbounded_channel();
        rx
    }

    pub fn broadcast_message(&self, message: StreamMessage) -> Result<()> {
        self.message_tx
            .send(message)
            .map_err(|e| PolyfillError::internal("Failed to broadcast message", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::StreamExt;
    use serde_json::Value;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    #[test]
    fn legacy_changes_decode_and_serialize_as_price_changes() {
        let envelope: MarketEnvelope = serde_json::from_str(
            r#"{"event_type":"price_change","asset_id":"a","changes":[
                {"side":"BUY","price":"0.08","size":"0"}]}"#,
        )
        .unwrap();
        let data = serde_json::to_value(envelope.into_event().unwrap()).unwrap();
        assert_eq!(data["price_changes"][0]["price"], "0.08");
        assert_eq!(data["price_changes"][0]["size"], "0");
        assert!(data.get("changes").is_none());
    }

    #[test]
    fn book_positions_and_sizes_are_lossless() {
        let snapshot: BookMessage = serde_json::from_str(
            r#"{
            "event_type":"book","asset_id":"a","hash":"","epoch":"e","seq":0,
            "bids":[{"price":"0.08","size":"1.000001"}],"asks":[]
        }"#,
        )
        .unwrap();
        assert_eq!(snapshot.epoch.as_deref(), Some("e"));
        assert_eq!(snapshot.seq, Some(0));
        assert_eq!(snapshot.hash.as_deref(), Some(""));
        assert_eq!(snapshot.bids.unwrap()[0].size, "1.000001");

        let delta: BookMessage = serde_json::from_str(
            r#"{
            "event_type":"price_change","market":"m","price_changes":[
                {"asset_id":"a","side":"BUY","price":"0.08","size":"1.000001",
                 "epoch":"e","seq":0,"hash":""},
                {"asset_id":"a","side":"BUY","price":"0.08","size":"0","epoch":"e","seq":1},
                {"asset_id":"b","side":"SELL","price":"0.92","size":"1","epoch":"f","seq":42},
                {"asset_id":"b","side":"SELL","price":"0.91","size":"2"}
            ]
        }"#,
        )
        .unwrap();
        let entries = delta.price_changes.unwrap();
        assert_eq!(entries[0].size, "1.000001");
        assert_eq!(entries[0].hash.as_deref(), Some(""));
        let positions: Vec<_> = entries
            .iter()
            .map(|entry| (entry.epoch.as_deref(), entry.seq))
            .collect();
        assert_eq!(
            positions,
            [
                (Some("e"), Some(0)),
                (Some("e"), Some(1)),
                (Some("f"), Some(42)),
                (None, None)
            ]
        );
    }

    #[tokio::test]
    async fn reconnect_discards_unread_market_batch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/market", listener.local_addr().unwrap());
        let server = async {
            for id in ["first", "fresh"] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
                let opening = peer.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&opening).unwrap()["type"],
                    "market"
                );
                let batch = serde_json::json!([
                    {"event_type":"book","asset_id":id},
                    {"event_type":"book","asset_id":"stale"}
                ]);
                peer.send(WsMessage::Text(batch.to_string())).await.unwrap();
            }
        };
        let client = async {
            let mut stream = WebSocketStream::new(&url);
            for id in ["first", "fresh"] {
                stream
                    .subscribe_public_orderbook(vec![id.into()], true)
                    .await
                    .unwrap();
                let StreamMessage::Market { data } = stream.next().await.unwrap().unwrap() else {
                    panic!("expected snapshot");
                };
                assert_eq!(data.asset_id.as_deref(), Some(id));
                if id == "first" {
                    // Simulate losing the underlying socket before the next poll.
                    stream.transport.disconnect();
                } else {
                    stream.disconnect();
                    assert!(stream.next().await.is_none());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client);
        })
        .await
        .expect("local reconnect stalled");
    }

    #[tokio::test]
    async fn user_frames_preserve_fills_errors_and_order_across_batches() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/user", listener.local_addr().unwrap());
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            let opening = peer.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&opening).unwrap();
            assert_eq!(request["type"], "USER");
            assert_eq!(request["markets"], serde_json::json!(["m"]));
            assert!(request["asset_ids"].is_null());
            assert!(
                request["auth"]
                    == serde_json::json!({
                        "apiKey": "test-key",
                        "secret": "test-secret",
                        "passphrase": "test-passphrase"
                    })
            );
            let order = r#"{"event_type":"order","type":"UPDATE","id":"resting",
                "market":"m","asset_id":"123","price":"0.57","side":"BUY",
                "original_size":"10","size_matched":"2.25","timestamp":"1738442465000"}"#;
            let trade = r#"{"event_type":"trade","type":"TRADE","id":"fill",
                "market":"m","asset_id":"123","price":"0.57","side":"SELL",
                "status":"MATCHED","size":"2.25","taker_order_id":"taking",
                "timestamp":1738442465001,"trader_side":"MAKER","maker_orders":[
                    {"order_id":"resting","asset_id":"123","matched_amount":"2.25",
                     "price":"0.57","outcome":"Yes"}]}"#;
            peer.send(WsMessage::Text(format!(
                r#"[{order},{{"error":"private detail"}},{trade}]"#
            )))
            .await
            .unwrap();
            peer.send(WsMessage::Binary(format!("[{trade},{order}]").into_bytes()))
                .await
                .unwrap();
            assert!(matches!(
                peer.next().await,
                Some(Ok(WsMessage::Text(text))) if text == "PING"
            ));
            peer.send(WsMessage::Text("PONG".into())).await.unwrap();
        };
        let client = async {
            let mut stream = WebSocketStream::new(&url).with_auth(WssAuth {
                api_key: "test-key".into(),
                secret: "test-secret".into(),
                passphrase: "test-passphrase".into(),
            });
            stream
                .subscribe_user_channel(vec!["m".into()])
                .await
                .unwrap();
            for expected in ["order", "error", "trade", "trade", "order", "pong"] {
                if expected == "pong" {
                    // The peer is idle until the client sends an application heartbeat.
                    let Some(Channel::User(timer, _)) = &mut stream.channel else {
                        panic!("expected USER channel");
                    };
                    timer.reset_immediately();
                }
                match stream.next().await.unwrap() {
                    Ok(StreamMessage::UserOrderUpdate {
                        data:
                            UserOrder::Exchange {
                                action,
                                size_matched,
                                timestamp,
                                ..
                            },
                    }) => {
                        assert_eq!(expected, "order");
                        assert_eq!(action, "UPDATE");
                        assert_eq!(size_matched.to_string(), "2.25");
                        assert_eq!(timestamp, 1738442465000);
                    },
                    Ok(StreamMessage::UserTrade {
                        data:
                            UserTrade::Exchange {
                                maker_orders,
                                status,
                                ..
                            },
                    }) => {
                        assert_eq!(expected, "trade");
                        assert_eq!(status, "MATCHED");
                        assert_eq!(maker_orders[0].order_id, "resting");
                    },
                    Err(error) => {
                        assert_eq!(expected, "error");
                        assert!(!format!("{error:?}").contains("private detail"));
                        assert!(matches!(
                            error,
                            PolyfillError::Stream {
                                kind: crate::errors::StreamErrorKind::SubscriptionFailed,
                                ..
                            }
                        ));
                    },
                    Ok(StreamMessage::Heartbeat { .. }) => assert_eq!(expected, "pong"),
                    other => panic!("unexpected USER event: {other:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client);
        })
        .await
        .expect("USER stream stalled");
    }

    #[test]
    fn user_event_rejects_errors_in_either_discriminator() {
        for (event_type, action) in [("order", "ERROR"), ("Error", "UPDATE")] {
            let error = user_event(serde_json::json!({
                "event_type": event_type, "type": action, "id": "resting",
                "market": "m", "asset_id": "123", "price": "0.57", "side": "BUY",
                "original_size": "10", "size_matched": "2.25", "timestamp": "1738442465000",
                "message": "private detail"
            }))
            .unwrap_err();
            assert!(!format!("{error:?}").contains("private detail"));
            assert!(matches!(
                error,
                PolyfillError::Stream {
                    kind: crate::errors::StreamErrorKind::SubscriptionFailed,
                    ..
                }
            ));
        }
    }

    #[test]
    fn user_frame_accepts_typed_events_and_redacts_decode_errors() {
        let mut pending = Default::default();
        let order = br#"{"type":"user_order_update","data":{"id":"o","token_id":"123",
            "side":"BUY","price":"0.57","original_size":"10","filled_size":"0",
            "remaining_size":"10","status":"LIVE","order_type":"GTC",
            "created_at":"2025-01-01T00:00:00Z","updated_at":"2025-01-01T00:00:00Z"}}"#;
        assert!(matches!(
            user_frame(order, &mut pending),
            Some(Ok(StreamMessage::UserOrderUpdate {
                data: UserOrder::Normalized(_)
            }))
        ));
        let trade = br#"{"type":"user_trade","data":{"id":"f","order_id":"o","token_id":"123",
            "side":"BUY","price":"0.57","size":"1","timestamp":"2025-01-01T00:00:00Z",
            "maker_address":"0x1111111111111111111111111111111111111111",
            "taker_address":"0x2222222222222222222222222222222222222222","fee":"0"}}"#;
        assert!(matches!(
            user_frame(trade, &mut pending),
            Some(Ok(StreamMessage::UserTrade {
                data: UserTrade::Normalized(_)
            }))
        ));
        assert!(matches!(
            user_frame(br#"{"type":"heartbeat","timestamp":123}"#, &mut pending),
            Some(Ok(StreamMessage::Heartbeat { timestamp })) if timestamp.timestamp() == 123
        ));
        for bad in [
            &b"\xff"[..],
            br#"{"event_type":"trade","side":"private detail"}"#,
            br#"{"type":"private detail"}"#,
        ] {
            let error = user_frame(bad, &mut pending).unwrap().unwrap_err();
            assert!(!format!("{error:?}").contains("private detail"));
            assert!(matches!(
                error,
                PolyfillError::Stream {
                    kind: crate::errors::StreamErrorKind::MessageCorrupted,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn user_unsubscribe_sends_only_requested_markets_and_preserves_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/user", listener.local_addr().unwrap());
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            let opening = peer.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&opening).unwrap()["markets"],
                serde_json::json!(["a", "b"])
            );
            for id in ["a", "b"] {
                let update = peer.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&update).unwrap(),
                    serde_json::json!({"operation":"unsubscribe","markets":[id]})
                );
            }
            peer.close(Some(CloseFrame {
                code: 1008.into(),
                reason: "rejected test-key test-passphrase".into(),
            }))
            .await
            .unwrap();
        };
        let client = async {
            let mut stream = WebSocketStream::new(&url).with_auth(WssAuth {
                api_key: "test-key".into(),
                secret: "test-secret".into(),
                passphrase: "test-passphrase".into(),
            });
            stream
                .subscribe_user_channel(vec!["a".into(), "b".into()])
                .await
                .unwrap();
            for id in ["a", "b"] {
                stream.unsubscribe_async(&[id.into()]).await.unwrap();
                assert!(stream
                    .subscribe_public_orderbook(vec!["x".into()], true)
                    .await
                    .is_err());
            }
            let StreamMessage::Closed { close, disposition } =
                stream.next().await.unwrap().unwrap()
            else {
                panic!("expected USER close");
            };
            assert_eq!(close.code, Some(1008));
            assert!(close.reason.is_empty());
            assert_eq!(disposition, CloseDisposition::Review);
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client);
        })
        .await
        .expect("local user subscription stalled");
    }

    async fn market_pair() -> (
        WebSocketStream,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/market", listener.local_addr().unwrap());
        let mut stream = WebSocketStream::new(&url);
        let (subscription, mut peer) = tokio::join!(
            stream.subscribe_public_orderbook(vec!["a".into()], false),
            async {
                let (socket, _) = listener.accept().await.unwrap();
                tokio_tungstenite::accept_async(socket).await.unwrap()
            }
        );
        subscription.unwrap();
        peer.next().await.unwrap().unwrap();
        (stream, peer)
    }

    #[tokio::test]
    async fn heartbeat_failure_follows_decoded_user_and_market_batches() {
        for user in [true, false] {
            let (mut stream, mut peer) = market_pair().await;
            let event = if user {
                stream.channel = Some(Channel::User(heartbeat_timer(), Default::default()));
                r#"{"type":"user_trade","data":{"id":"f","order_id":"o","token_id":"123",
                    "side":"BUY","price":"0.57","size":"1","timestamp":"2025-01-01T00:00:00Z",
                    "maker_address":"0x1111111111111111111111111111111111111111",
                    "taker_address":"0x2222222222222222222222222222222222222222","fee":"0"}}"#
            } else {
                r#"{"event_type":"book","asset_id":"a"}"#
            };
            peer.send(WsMessage::Text(format!("[{event},{event},{event}]")))
                .await
                .unwrap();
            stream.next().await.unwrap().unwrap();

            // A local close makes the next PING fail without racing a TCP reset.
            let socket = stream.transport.connection_mut().unwrap();
            socket.close(None).await.unwrap();
            let timer = match stream.channel.as_mut().unwrap() {
                Channel::User(timer, _) | Channel::Market(timer) => timer,
            };
            timer.reset_at(Instant::now() - Duration::from_secs(1));
            for _ in 0..2 {
                let item = stream.next().await.unwrap().unwrap();
                assert!(matches!(
                    (user, item),
                    (true, StreamMessage::UserTrade { .. }) | (false, StreamMessage::Market { .. })
                ));
                assert!(!stream.is_connected());
            }
            assert!(stream.next().await.unwrap().is_err());
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn subscription_changes_preserve_a_backpressured_peer_close() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, mut peer) = market_pair().await;
            let close = SocketClose {
                code: Some(1000),
                reason: "All subscribed assets resolved".into(),
            };
            crate::transport::tests::backpressure_close(&mut stream.transport, close.clone()).await;
            assert!(futures::poll!(stream.next()).is_pending());
            tokio::task::yield_now().await;

            for result in [
                stream
                    .subscribe_public_orderbook(vec!["b".into()], true)
                    .await,
                stream.unsubscribe_async(&["a".into()]).await,
            ] {
                assert!(matches!(
                    result,
                    Err(PolyfillError::Stream {
                        kind: crate::errors::StreamErrorKind::SubscriptionFailed,
                        ..
                    })
                ));
            }

            let StreamMessage::Closed {
                close: event,
                disposition,
            } = stream.next().await.unwrap().unwrap()
            else {
                panic!("expected the original peer close");
            };
            assert_eq!(event, close);
            assert_eq!(disposition, CloseDisposition::Resolved);
            assert!(stream.next().await.is_none());
            assert!(matches!(peer.next().await, Some(Ok(WsMessage::Close(_)))));
        })
        .await
        .expect("backpressured close stalled");
    }

    #[tokio::test]
    async fn unread_snapshot_cannot_confirm_a_readded_asset() {
        for (confirmed, resolved, expected) in [
            (true, false, CloseDisposition::Retry),
            (false, false, CloseDisposition::Retry),
            (true, true, CloseDisposition::Resolved),
        ] {
            tokio::time::timeout(Duration::from_secs(3), async {
                let (mut stream, mut peer) = market_pair().await;
                stream
                    .subscribe_public_orderbook(vec!["b".into()], true)
                    .await
                    .unwrap();
                peer.next().await.unwrap().unwrap();
                let snapshot = WsMessage::Text(r#"{"event_type":"book","asset_id":"b"}"#.into());
                if confirmed {
                    peer.send(snapshot.clone()).await.unwrap();
                    stream.next().await.unwrap().unwrap();
                }

                // A separate frame is already on the wire when B is removed.
                peer.send(snapshot).await.unwrap();
                stream.unsubscribe_async(&["b".into()]).await.unwrap();
                peer.next().await.unwrap().unwrap();
                if resolved {
                    peer.send(WsMessage::Text(
                        r#"{"event_type":"market_resolved","assets_ids":["b"]}"#.into(),
                    ))
                    .await
                    .unwrap();
                }
                peer.close(Some(CloseFrame {
                    code: 1000.into(),
                    reason: "All subscribed assets resolved".into(),
                }))
                .await
                .unwrap();
                stream
                    .subscribe_public_orderbook(vec!["b".into()], true)
                    .await
                    .unwrap();
                let StreamMessage::Market { data } = stream.next().await.unwrap().unwrap() else {
                    panic!("expected unread snapshot");
                };
                assert_eq!(data.asset_id.as_deref(), Some("b"));
                if resolved {
                    stream.next().await.unwrap().unwrap();
                }
                let StreamMessage::Closed { disposition, .. } =
                    stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected close");
                };
                assert_eq!(disposition, expected);
            })
            .await
            .expect("local re-addition script stalled");
        }
    }

    #[tokio::test]
    async fn earlier_close_and_buffered_data_cannot_confirm_a_later_addition() {
        let resolution = r#"{"event_type":"market_resolved","assets_ids":["a"]}"#;
        let snapshot = r#"{"event_type":"book","asset_id":"b"}"#;
        assert_addition_retries(&[&format!("[{resolution},{snapshot}]")]).await;
        assert_addition_retries(&[resolution, snapshot]).await;
    }

    async fn assert_addition_retries(frames: &[&str]) {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, mut peer) = market_pair().await;
            for &frame in frames {
                peer.send(WsMessage::Text(frame.into())).await.unwrap();
            }

            // Keep TCP open so the update can flush after the peer sent its close.
            peer.close(Some(CloseFrame {
                code: 1000.into(),
                reason: "All subscribed assets resolved".into(),
            }))
            .await
            .unwrap();
            let StreamMessage::Market { data } = stream.next().await.unwrap().unwrap() else {
                panic!("expected resolution");
            };
            assert_eq!(data.assets_ids, ["a"]);
            stream
                .subscribe_public_orderbook(vec!["b".into()], false)
                .await
                .unwrap();
            let StreamMessage::Market { data } = stream.next().await.unwrap().unwrap() else {
                panic!("expected buffered snapshot");
            };
            assert_eq!(data.asset_id.as_deref(), Some("b"));
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamMessage::Closed {
                    disposition: CloseDisposition::Retry,
                    ..
                }
            ));
            assert!(stream.next().await.is_none());
        })
        .await
        .expect("local close race stalled");
    }

    #[tokio::test]
    async fn malformed_market_entry_preserves_neighbors_without_confirming_addition() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, mut peer) = market_pair().await;
            stream
                .subscribe_public_orderbook(vec!["b".into()], false)
                .await
                .unwrap();
            peer.next().await.unwrap().unwrap();
            let frame = r#"[{"event_type":"book","asset_id":"a","seq":1},
                {"event_type":"book","asset_id":"b","seq":"bad"},
                {"event_type":"book","asset_id":"a","seq":2}]"#;
            peer.send(WsMessage::Text(frame.into())).await.unwrap();
            peer.close(Some(CloseFrame {
                code: 1000.into(),
                reason: "All subscribed assets resolved".into(),
            }))
            .await
            .unwrap();
            assert!(matches!(
                stream.next().await,
                Some(Ok(StreamMessage::Market { data })) if data.seq == Some(1)
            ));
            assert!(matches!(stream.next().await, Some(Err(_))));
            assert!(matches!(
                stream.next().await,
                Some(Ok(StreamMessage::Market { data })) if data.seq == Some(2)
            ));
            assert!(matches!(
                stream.next().await,
                Some(Ok(StreamMessage::Closed {
                    disposition: CloseDisposition::Retry,
                    ..
                }))
            ));
        })
        .await
        .expect("local malformed market batch stalled");
    }

    #[tokio::test]
    async fn rejected_market_additions_do_not_confirm_assets() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, mut peer) = market_pair().await;
            stream
                .subscribe_public_orderbook(vec!["b".into()], false)
                .await
                .unwrap();
            peer.next().await.unwrap().unwrap();
            for frame in [
                r#"{"error":"invalid subscription","asset_id":"b"}"#,
                r#"[{"success":false,"event_type":"book","asset_id":"b"},
                    {"event_type":"error","asset_id":"b"},
                    {"type":"ERROR","event_type":"market_resolved","assets_ids":["b"]},
                    {"event_type":"book","asset_id":"a"}]"#,
            ] {
                peer.send(WsMessage::Text(frame.into())).await.unwrap();
            }
            peer.close(Some(CloseFrame {
                code: 1000.into(),
                reason: "All subscribed assets resolved".into(),
            }))
            .await
            .unwrap();
            for _ in 0..4 {
                assert!(matches!(
                    stream.next().await,
                    Some(Err(PolyfillError::Stream {
                        kind: crate::errors::StreamErrorKind::SubscriptionFailed,
                        ..
                    }))
                ));
            }
            assert!(matches!(
                stream.next().await,
                Some(Ok(StreamMessage::Market { data })) if data.asset_id.as_deref() == Some("a")
            ));
            assert!(matches!(
                stream.next().await,
                Some(Ok(StreamMessage::Closed {
                    disposition: CloseDisposition::Retry,
                    ..
                }))
            ));
        })
        .await
        .expect("local rejection script stalled");
    }

    #[tokio::test]
    async fn only_explicit_resolution_for_each_addition_allows_a_resolved_close() {
        for (event, reason, expected) in [
            (
                r#"{"event_type":"book","asset_id":"a"}"#,
                "All subscribed assets resolved",
                CloseDisposition::Retry,
            ),
            (
                r#"{"event_type":"notice","asset_id":"b","price_changes":[
                    {"asset_id":"b","side":"BUY","price":"0.1","size":"1"}]}"#,
                "All subscribed assets resolved",
                CloseDisposition::Retry,
            ),
            (
                r#"{"asset_id":"b"}"#,
                "All subscribed assets resolved",
                CloseDisposition::Retry,
            ),
            (
                r#"{"event_type":"book","asset_id":"b"}"#,
                "All subscribed assets resolved",
                CloseDisposition::Retry,
            ),
            (
                r#"{"event_type":"price_change","price_changes":[
                    {"asset_id":"b","side":"BUY","price":"0.1","size":"1"}]}"#,
                "All subscribed assets resolved",
                CloseDisposition::Retry,
            ),
            (
                r#"{"event_type":"market_resolved","assets_ids":["b"]}"#,
                "All subscribed assets resolved",
                CloseDisposition::Resolved,
            ),
            (
                r#"{"event_type":"market_resolved","assets_ids":["a","b"]}"#,
                "done",
                CloseDisposition::Resolved,
            ),
        ] {
            tokio::time::timeout(Duration::from_secs(3), async {
                let (mut stream, mut peer) = market_pair().await;
                stream
                    .subscribe_public_orderbook(vec!["a".into(), "b".into()], false)
                    .await
                    .unwrap();
                let update = peer.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&update).unwrap(),
                    serde_json::json!({"operation":"subscribe","assets_ids":["a","b"]})
                );
                peer.send(WsMessage::Text(event.into())).await.unwrap();
                peer.close(Some(CloseFrame {
                    code: 1000.into(),
                    reason: reason.into(),
                }))
                .await
                .unwrap();
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    StreamMessage::Market { .. }
                ));
                let StreamMessage::Closed { disposition, .. } =
                    stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected close");
                };
                assert_eq!(disposition, expected);
            })
            .await
            .expect("local addition script stalled");
        }
    }

    #[tokio::test]
    async fn canceled_subscription_cannot_flush_on_a_later_poll() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, mut peer) = market_pair().await;
            {
                let update = stream.subscribe_public_orderbook(vec!["b".into()], false);
                tokio::pin!(update);
                // Force the TCP write to yield after tungstenite buffers the frame,
                // without depending on platform-specific socket buffer sizes.
                crate::transport::tests::exhaust_budget().await;
                assert!(futures::poll!(update.as_mut()).is_pending());
            }
            assert!(!stream.is_connected());
            assert!(stream.next().await.is_none());
            assert!(!matches!(peer.next().await, Some(Ok(_))));
        })
        .await
        .expect("canceled subscription left the socket open");
    }

    #[tokio::test]
    async fn market_socket_heartbeat_and_close_policy() {
        for (initial_dump, code, reason, resolved, expected) in [
            (true, 1013, "busy", true, CloseDisposition::Retry),
            (false, 1000, "done", true, CloseDisposition::Resolved),
            (true, 1000, "maintenance", false, CloseDisposition::Retry),
            (
                false,
                1000,
                "All subscribed assets resolved",
                false,
                CloseDisposition::Resolved,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/ws/market", listener.local_addr().unwrap());
            let server = async {
                let (socket, _) = listener.accept().await.unwrap();
                let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
                let opening = peer.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&opening).unwrap(),
                    serde_json::json!({
                        "type":"market","assets_ids":["a","b"],"initial_dump":initial_dump,
                        "custom_feature_enabled":true
                    })
                );
                peer.send(WsMessage::Ping(vec![7])).await.unwrap();
                let mut text_ping = false;
                let mut control_pong = false;
                while !text_ping || !control_pong {
                    match peer.next().await.unwrap().unwrap() {
                        WsMessage::Text(text) if text == "PING" => {
                            text_ping = true;
                            peer.send(WsMessage::Text("PONG".into())).await.unwrap();
                        },
                        WsMessage::Pong(data) if data == [7] => control_pong = true,
                        other => panic!("unexpected heartbeat: {other:?}"),
                    }
                }
                peer.send(WsMessage::Text(
                    r#"[
                    {"event_type":"book","asset_id":"a","bids":[],"asks":[]},
                    {"event_type":"tick_size_change","asset_id":"b",
                     "old_tick_size":"0.01","new_tick_size":"0.001"}
                ]"#
                    .into(),
                ))
                .await
                .unwrap();
                let ids = ["a", if resolved { "b" } else { "other" }];
                let resolution =
                    serde_json::json!({"event_type":"market_resolved","assets_ids":ids});
                peer.send(WsMessage::Text(resolution.to_string()))
                    .await
                    .unwrap();
                peer.close(Some(CloseFrame {
                    code: code.into(),
                    reason: reason.into(),
                }))
                .await
                .unwrap();
            };
            let client = async {
                let mut stream = WebSocketStream::new(&url);
                stream
                    .subscribe_public_orderbook(vec!["a".into(), "b".into()], initial_dump)
                    .await
                    .unwrap();
                // Trigger the same scheduled send without a ten-second wall-clock sleep.
                let Some(Channel::Market(timer)) = &mut stream.channel else {
                    panic!("expected market channel");
                };
                timer.reset_immediately();
                let StreamMessage::Market { data: book } = stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected snapshot")
                };
                assert_eq!(book.asset_id.as_deref(), Some("a"));
                assert_eq!((book.epoch, book.seq), (None, None));
                let StreamMessage::Market { data: tick } = stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected tick change")
                };
                assert_eq!(tick.event_type.as_deref(), Some("tick_size_change"));
                assert_eq!(tick.asset_id.as_deref(), Some("b"));
                assert_eq!(tick.old_tick_size.as_deref(), Some("0.01"));
                assert_eq!(tick.new_tick_size.as_deref(), Some("0.001"));
                let StreamMessage::Market { data } = stream.next().await.unwrap().unwrap() else {
                    panic!("expected resolution")
                };
                assert_eq!(data.event_type.as_deref(), Some("market_resolved"));
                let StreamMessage::Closed { close, disposition } =
                    stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected close")
                };
                assert_eq!(close.code, Some(code));
                assert_eq!(close.reason, reason);
                assert_eq!(disposition, expected);
                assert!(!stream.is_connected());
                assert!(stream.next().await.is_none());
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(server, client);
            })
            .await
            .expect("local market script stalled");
        }
    }
}
