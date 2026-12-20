//! Async streaming functionality for Polymarket client
//!
//! This module provides high-performance streaming capabilities for
//! real-time market data and order updates.

use crate::errors::{PolyfillError, Result};
use crate::transport::{RawMessage, WsTransport};
use crate::types::*;
use chrono::Utc;
use futures::{Future, SinkExt, Stream, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, Interval, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, error, info, warn};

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

#[derive(Debug)]
enum Channel {
    User,
    Market(Interval),
}

/// WebSocket-based market stream implementation
///
/// Pass the complete CLOB URL to [`Self::new`]. Keep polling the stream to drive
/// text PING every ten seconds, independently of incoming data and control frames.
/// A peer close produces one [`StreamMessage::Closed`] followed by EOF. Callers
/// own retry/backoff: 1013 is retryable, and 1000 is retryable unless the peer
/// explicitly reports all subscribed assets resolved or every tracked asset has
/// a `market_resolved` event. Going away, server failures (1011–1013) and
/// empty close frames also suggest retry; other codes require review.
#[derive(Debug)]
pub struct WebSocketStream {
    /// WebSocket transport
    transport: WsTransport,
    /// Authentication credentials
    auth: Option<WssAuth>,
    /// Unsubscribing the last ID does not change the socket's protocol.
    channel: Option<Channel>,
    /// Asset ID to resolution status, scoped to this connection.
    assets: HashMap<String, bool>,
    pending: std::vec::IntoIter<BookMessage>,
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
        }
    }

    fn disconnect(&mut self) {
        self.transport.disconnect();
        self.channel = None;
        self.pending = Default::default();
        self.assets.clear();
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        if !self.transport.is_connected() {
            self.disconnect();
            self.transport.connect().await?;
        }
        Ok(())
    }

    async fn send(&mut self, request: &impl serde::Serialize) -> Result<()> {
        if let Err(error) = self.transport.send(request).await {
            self.disconnect();
            return Err(error);
        }
        Ok(())
    }

    /// Set authentication credentials
    pub fn with_auth(mut self, auth: WssAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Send an authenticated user subscription. Returns a connection or subscription
    /// error for unsupported channels, mixed sockets, or failed writes.
    pub async fn subscribe_async(&mut self, subscription: WssSubscription) -> Result<()> {
        if subscription.channel_type != "USER" || matches!(self.channel, Some(Channel::Market(_))) {
            return Err(PolyfillError::stream(
                "Use a separate public orderbook connection for market data",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        self.ensure_connected().await?;
        self.channel = Some(Channel::User);
        self.send(&subscription).await
    }

    /// Subscribe to user channel (orders and trades)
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
    /// socket already used for user data, connection failure or send failure.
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
        if asset_ids.is_empty() || matches!(self.channel, Some(Channel::User)) {
            return Err(PolyfillError::stream(
                "A market subscription requires assets and a dedicated connection",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        self.ensure_connected().await?;
        let message = if self.channel.is_some() {
            MarketRequest::Update {
                assets_ids: &asset_ids,
                operation: "subscribe",
            }
        } else {
            let period = Duration::from_secs(10);
            let mut timer = tokio::time::interval_at(Instant::now() + period, period);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            self.channel = Some(Channel::Market(timer));
            MarketRequest::Open {
                assets_ids: &asset_ids,
                custom_feature_enabled: true,
                initial_dump,
                r#type: "market",
            }
        };
        self.send(&message).await?;
        for id in asset_ids {
            self.assets.entry(id).or_insert(false);
        }
        Ok(())
    }

    /// Remove only `ids` (public asset IDs or USER condition IDs).
    /// Returns an error without a subscription, for empty input or on send failure.
    pub async fn unsubscribe_async(&mut self, ids: &[String]) -> Result<()> {
        if ids.is_empty() || self.channel.is_none() {
            return Err(PolyfillError::stream(
                "Unsubscribe requires an active channel and IDs",
                crate::errors::StreamErrorKind::SubscriptionFailed,
            ));
        }
        if matches!(self.channel, Some(Channel::User)) {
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

    fn close_disposition(&self, close: &SocketClose) -> CloseDisposition {
        match close.code {
            Some(1000)
                if !self.assets.is_empty()
                    && (self.assets.values().all(|resolved| *resolved)
                        || close
                            .reason
                            .eq_ignore_ascii_case("all subscribed assets resolved")) =>
            {
                CloseDisposition::Resolved
            },
            Some(1000 | 1001 | 1011 | 1012 | 1013) | None => CloseDisposition::Retry,
            Some(_) => CloseDisposition::Review,
        }
    }

    fn market_event(&mut self, data: BookMessage) -> StreamMessage {
        if data.event_type.as_deref() == Some("market_resolved") {
            for id in &data.assets_ids {
                if let Some(resolved) = self.assets.get_mut(id) {
                    *resolved = true;
                }
            }
        }
        StreamMessage::Market { data }
    }

    fn poll_heartbeat(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let (Some(Channel::Market(timer)), Some(socket)) =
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

impl Stream for WebSocketStream {
    type Item = Result<StreamMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Err(error) = std::task::ready!(self.poll_heartbeat(cx)) {
                self.disconnect();
                return Poll::Ready(Some(Err(error)));
            }
            if let Some(data) = self.pending.next() {
                return Poll::Ready(Some(Ok(self.market_event(data))));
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
            match message {
                RawMessage::Close(close) => {
                    let disposition = self.close_disposition(&close);
                    self.disconnect();
                    return Poll::Ready(Some(Ok(StreamMessage::Closed { close, disposition })));
                },
                RawMessage::Text(text) if text == "PONG" => continue,
                RawMessage::Text(_) | RawMessage::Binary(_)
                    if matches!(self.channel, Some(Channel::User)) =>
                {
                    return Poll::Ready(Some(Ok(StreamMessage::Heartbeat {
                        timestamp: Utc::now(),
                    })));
                },
                RawMessage::Text(text) => {
                    if text.trim_start().starts_with('[') {
                        self.pending = serde_json::from_str::<Vec<BookMessage>>(&text)?.into_iter();
                        continue;
                    }
                    let data = serde_json::from_str(&text)?;
                    return Poll::Ready(Some(Ok(self.market_event(data))));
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
// LIVE DATA STREAM (wss://ws-live-data.polymarket.com)
// ============================================================================

use crate::types::{LiveDataMessage, LiveDataRequest, LiveDataSubscription, LiveTopic, Symbol};

/// Live data WebSocket stream for crypto prices and other feeds
pub struct LiveDataStream {
    /// WebSocket transport
    transport: WsTransport,
    /// Current subscriptions
    subscriptions: Vec<LiveDataSubscription>,
    /// Message sender retained to keep the receiver open
    _tx: mpsc::UnboundedSender<LiveDataMessage>,
    /// Message receiver
    rx: mpsc::UnboundedReceiver<LiveDataMessage>,
    /// Staleness threshold - if no message received within this duration, reconnect
    staleness_threshold: Option<std::time::Duration>,
    /// Last message time (for staleness check)
    last_message_instant: Option<std::time::Instant>,
    /// Connection state for auto-reconnect
    connection_state: ConnectionState,
}

impl LiveDataStream {
    /// Default URL for live data WebSocket
    pub const DEFAULT_URL: &'static str = "wss://ws-live-data.polymarket.com";

    /// Create a new live data stream with default URL
    pub fn new() -> Self {
        Self::with_url(Self::DEFAULT_URL)
    }

    /// Create a new live data stream with custom URL
    pub fn with_url(url: &str) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();

        Self {
            transport: WsTransport::new(url),
            subscriptions: Vec::new(),
            _tx: tx,
            rx,
            staleness_threshold: None,
            last_message_instant: None,
            connection_state: ConnectionState::Connected,
        }
    }

    /// Set staleness threshold - stream will auto-reconnect if no message received within this duration
    pub fn with_staleness_threshold(mut self, threshold: std::time::Duration) -> Self {
        self.staleness_threshold = Some(threshold);
        self
    }

    /// Connect to the WebSocket
    pub async fn connect(&mut self) -> Result<()> {
        self.transport.connect().await?;
        self.last_message_instant = Some(std::time::Instant::now());
        Ok(())
    }

    /// Send a message to the WebSocket
    async fn send_message(&mut self, message: Value) -> Result<()> {
        self.transport.send(&message).await
    }

    /// Subscribe to a live data topic
    pub async fn subscribe(&mut self, subscription: LiveDataSubscription) -> Result<()> {
        // Ensure connection
        if !self.transport.is_connected() {
            self.connect().await?;
        }

        // Send subscription message
        let request = LiveDataRequest {
            action: "subscribe".to_string(),
            subscriptions: vec![subscription.clone()],
        };

        let message = serde_json::to_value(&request).map_err(|e| {
            PolyfillError::parse(format!("Failed to serialize subscription: {}", e), None)
        })?;

        self.send_message(message).await?;
        self.subscriptions.push(subscription.clone());

        info!("Subscribed to live data topic: {}", subscription.topic);
        Ok(())
    }

    /// Subscribe to a price feed (simplified API)
    pub async fn subscribe_price(&mut self, topic: LiveTopic, symbol: Symbol) -> Result<()> {
        self.subscribe(LiveDataSubscription::price(topic, symbol))
            .await
    }

    /// Unsubscribe from topics
    pub async fn unsubscribe(&mut self, topics: &[String]) -> Result<()> {
        let subs_to_remove: Vec<_> = self
            .subscriptions
            .iter()
            .filter(|s| topics.contains(&s.topic))
            .cloned()
            .collect();

        if !subs_to_remove.is_empty() {
            let request = LiveDataRequest {
                action: "unsubscribe".to_string(),
                subscriptions: subs_to_remove,
            };

            let message = serde_json::to_value(&request).map_err(|e| {
                PolyfillError::parse(format!("Failed to serialize unsubscription: {}", e), None)
            })?;

            self.send_message(message).await?;
        }

        self.subscriptions.retain(|s| !topics.contains(&s.topic));
        info!("Unsubscribed from {} topics", topics.len());
        Ok(())
    }

    /// Send a ping to keep the connection alive
    pub async fn ping(&mut self) -> Result<()> {
        self.transport.ping().await
    }

    /// Parse a live data message
    fn parse_message(&self, text: &str) -> Result<LiveDataMessage> {
        debug!("Raw WebSocket message: {}", text);
        serde_json::from_str(text).map_err(|e| {
            PolyfillError::parse(
                format!("Failed to parse live data message: {} (raw: {})", e, text),
                Some(Box::new(e)),
            )
        })
    }

    /// Check if the stream is connected
    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    /// Get connection statistics
    pub fn get_stats(&self) -> StreamStats {
        self.transport.stats().clone()
    }

    /// Check if the stream is stale (no messages within threshold)
    pub fn is_stale(&self) -> bool {
        match (self.staleness_threshold, self.last_message_instant) {
            (Some(threshold), Some(last)) => last.elapsed() > threshold,
            _ => false,
        }
    }

    /// Reconnect with exponential backoff, resubscribing to previous topics
    async fn reconnect(&mut self) -> Result<()> {
        self.transport.reconnect().await?;
        self.last_message_instant = Some(std::time::Instant::now());

        // Resubscribe to previous topics
        let subscriptions = self.subscriptions.clone();
        for subscription in subscriptions {
            if let Err(e) = self.subscribe(subscription).await {
                warn!("Failed to resubscribe: {}", e);
            }
        }

        Ok(())
    }

    /// Get the next message (convenience method for non-Stream usage)
    pub async fn next_message(&mut self) -> Option<Result<LiveDataMessage>> {
        // Check for staleness and reconnect if needed
        if self.is_stale() {
            warn!("Stream stale, triggering reconnect");
            if let Err(e) = self.reconnect().await {
                return Some(Err(e));
            }
        }

        // Use transport's recv which handles ping/pong automatically
        match self.transport.recv().await {
            Some(Ok(RawMessage::Text(text))) => {
                self.last_message_instant = Some(std::time::Instant::now());
                Some(self.parse_message(&text))
            },
            Some(Ok(RawMessage::Close(_))) => None,
            Some(Ok(RawMessage::Binary(_))) => {
                // Ignore binary messages, recurse
                Box::pin(self.next_message()).await
            },
            Some(Err(e)) => Some(Err(e)),
            None => None,
        }
    }
}

impl Default for LiveDataStream {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveDataStream {
    /// Start a reconnection attempt
    ///
    /// Creates a future that will reconnect and resubscribe to all topics.
    fn start_reconnect(&mut self) {
        let url = self.transport.url().to_string();
        let config = self.transport.reconnect_config().clone();
        let subscriptions = self.subscriptions.clone();

        info!("Starting reconnection to {}", url);

        let future = Box::pin(async move {
            let mut transport = WsTransport::new(&url).with_reconnect_config(config);
            transport.reconnect().await?;

            // Resubscribe to all previous topics
            for subscription in &subscriptions {
                let request = LiveDataRequest {
                    action: "subscribe".to_string(),
                    subscriptions: vec![subscription.clone()],
                };
                let message = serde_json::to_value(&request).map_err(|e| {
                    PolyfillError::parse(format!("Failed to serialize subscription: {}", e), None)
                })?;
                transport.send(&message).await?;
                info!("Resubscribed to topic: {}", subscription.topic);
            }

            Ok(ReconnectResult { transport })
        });

        self.connection_state = ConnectionState::Reconnecting(future);
    }
}

impl Stream for LiveDataStream {
    type Item = Result<LiveDataMessage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            // Handle connection state machine
            match &mut self.connection_state {
                ConnectionState::Failed => {
                    return Poll::Ready(None);
                },

                ConnectionState::Reconnecting(future) => {
                    match future.as_mut().poll(cx) {
                        Poll::Ready(Ok(result)) => {
                            // Reconnect succeeded - swap in new transport
                            info!("Reconnection successful");
                            self.transport = result.transport;
                            self.last_message_instant = Some(std::time::Instant::now());
                            self.connection_state = ConnectionState::Connected;
                            continue;
                        },
                        Poll::Ready(Err(e)) => {
                            error!("Reconnection failed permanently: {}", e);
                            self.connection_state = ConnectionState::Failed;
                            return Poll::Ready(Some(Err(e)));
                        },
                        Poll::Pending => return Poll::Pending,
                    }
                },

                ConnectionState::Connected => {
                    // First check internal channel
                    if let Poll::Ready(Some(message)) = self.rx.poll_recv(cx) {
                        return Poll::Ready(Some(Ok(message)));
                    }

                    // Check for staleness
                    let heartbeat_timeout = self
                        .staleness_threshold
                        .unwrap_or(self.transport.reconnect_config().heartbeat_timeout);
                    if self.transport.is_stale(heartbeat_timeout) {
                        warn!(
                            "Connection stale (no activity for {:?}), triggering reconnect",
                            heartbeat_timeout
                        );
                        self.transport.disconnect();
                        self.start_reconnect();
                        continue;
                    }

                    // Check WebSocket connection via transport
                    if let Some(connection) = self.transport.connection_mut() {
                        match connection.poll_next_unpin(cx) {
                            Poll::Ready(Some(Ok(
                                tokio_tungstenite::tungstenite::Message::Text(text),
                            ))) => {
                                // Skip empty messages
                                if text.is_empty() {
                                    cx.waker().wake_by_ref();
                                    return Poll::Pending;
                                }
                                self.transport.stats_mut().messages_received += 1;
                                self.transport.stats_mut().last_message_time = Some(Utc::now());
                                self.transport.reset_activity();
                                self.last_message_instant = Some(std::time::Instant::now());
                                return Poll::Ready(Some(self.parse_message(&text)));
                            },
                            Poll::Ready(Some(Ok(
                                tokio_tungstenite::tungstenite::Message::Ping(data),
                            ))) => {
                                // Handle ping - send pong
                                self.transport.reset_activity();
                                if let Some(conn) = self.transport.connection_mut() {
                                    let pong = tokio_tungstenite::tungstenite::Message::Pong(data);
                                    let _ = futures::executor::block_on(futures::SinkExt::send(
                                        conn, pong,
                                    ));
                                }
                                cx.waker().wake_by_ref();
                                return Poll::Pending;
                            },
                            Poll::Ready(Some(Ok(
                                tokio_tungstenite::tungstenite::Message::Pong(_),
                            ))) => {
                                self.transport.reset_activity();
                                cx.waker().wake_by_ref();
                                return Poll::Pending;
                            },
                            Poll::Ready(Some(Ok(
                                tokio_tungstenite::tungstenite::Message::Close(_),
                            ))) => {
                                info!("LiveData WebSocket connection closed by server, triggering reconnect");
                                self.transport.disconnect();
                                self.start_reconnect();
                                continue;
                            },
                            Poll::Ready(Some(Ok(_))) => {
                                // Ignore other messages, wake to poll again
                                cx.waker().wake_by_ref();
                                return Poll::Pending;
                            },
                            Poll::Ready(Some(Err(e))) => {
                                warn!("WebSocket error: {}, triggering reconnect", e);
                                self.transport.stats_mut().errors += 1;
                                self.transport.disconnect();
                                self.start_reconnect();
                                continue;
                            },
                            Poll::Ready(None) => {
                                info!("WebSocket stream ended, triggering reconnect");
                                self.transport.disconnect();
                                self.start_reconnect();
                                continue;
                            },
                            Poll::Pending => return Poll::Pending,
                        }
                    } else {
                        // No connection - start reconnect
                        info!("No WebSocket connection, triggering reconnect");
                        self.start_reconnect();
                        continue;
                    }
                },
            }
        }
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
    /// Price changes (delta message format)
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

    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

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
        };
        let client = async {
            let mut stream = WebSocketStream::new(&url).with_auth(WssAuth {
                address: String::new(),
                signature: String::new(),
                timestamp: 0,
                nonce: String::new(),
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
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client);
        })
        .await
        .expect("local user subscription stalled");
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
