//! Async streaming functionality for Polymarket client
//!
//! This module provides high-performance streaming capabilities for
//! real-time market data and order updates.

use crate::errors::{PolyfillError, Result};
use crate::transport::{RawMessage, WsTransport};
use crate::types::*;
use chrono::Utc;
use futures::{Future, SinkExt, Stream};
use std::collections::{HashMap, HashSet};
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

#[derive(Debug)]
enum Channel {
    User,
    Market(Interval),
}

#[derive(Debug)]
enum AssetState {
    Active,
    Resolved,
    // Retain subscription history until disconnect: unread frames have no subscription ID.
    Removed,
    Readded,
}

/// WebSocket-based market stream implementation
///
/// Pass the complete CLOB URL to [`Self::new`]. Keep polling the stream to drive
/// text PING every ten seconds, independently of incoming data and control frames.
/// A peer close produces one [`StreamMessage::Closed`] followed by EOF. Callers
/// own retry/backoff: 1013 is retryable, and 1000 is retryable unless the peer
/// explicitly reports all subscribed assets resolved or every tracked asset has
/// a `market_resolved` event. An all-resolved close can race an addition, so
/// newly added assets must first appear in market data or a resolution event.
/// For re-added assets only a resolution event suffices, since unread market
/// data may predate the unsubscribe. While acknowledging a peer close, changes
/// are rejected until the stream delivers `Closed`.
/// Going away, server failures (1011–1013) and empty close frames also suggest
/// retry; other codes require review.
#[derive(Debug)]
pub struct WebSocketStream {
    /// WebSocket transport
    transport: WsTransport,
    /// Authentication credentials
    auth: Option<WssAuth>,
    /// Unsubscribing the last ID does not change the socket's protocol.
    channel: Option<Channel>,
    /// Subscription history on this socket, excluding unconfirmed first additions.
    assets: HashMap<String, AssetState>,
    /// A successful write does not imply peer receipt of a first addition.
    pending_additions: HashSet<String>,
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
            pending_additions: HashSet::new(),
            pending: Default::default(),
        }
    }

    fn disconnect(&mut self) {
        self.transport.disconnect();
        self.channel = None;
        self.pending = Default::default();
        self.assets.clear();
        self.pending_additions.clear();
    }

    fn ensure_not_closing(&self) -> Result<()> {
        if self.transport.is_closing() {
            return Err(PolyfillError::stream(
                "Poll the pending peer close before changing subscriptions",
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
    /// error for unsupported channels, mixed or closing sockets, or failed writes.
    /// Canceling an in-flight write disconnects the socket.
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
        if asset_ids.is_empty() || matches!(self.channel, Some(Channel::User)) {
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
        if updating {
            for id in asset_ids {
                match self.assets.get_mut(&id) {
                    Some(state @ AssetState::Removed) => *state = AssetState::Readded,
                    Some(_) => {},
                    None => {
                        self.pending_additions.insert(id);
                    },
                }
            }
        } else {
            self.assets
                .extend(asset_ids.into_iter().map(|id| (id, AssetState::Active)));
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
            if let Some(state) = self.assets.get_mut(id) {
                *state = AssetState::Removed;
            } else if let Some(id) = self.pending_additions.take(id) {
                self.assets.insert(id, AssetState::Removed);
            }
        }
        Ok(())
    }

    fn all_assets_resolved(&self, reason: &str) -> bool {
        if !self.pending_additions.is_empty() {
            return false;
        }
        let peer_resolved_all = reason.eq_ignore_ascii_case("all subscribed assets resolved");
        let mut subscribed = false;
        for state in self.assets.values() {
            match state {
                AssetState::Removed => continue,
                AssetState::Readded => return false,
                AssetState::Active if !peer_resolved_all => return false,
                AssetState::Active | AssetState::Resolved => subscribed = true,
            }
        }
        subscribed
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
                    if !matches!(state, AssetState::Removed) {
                        *state = AssetState::Resolved;
                    }
                } else if let Some(id) = self.pending_additions.take(id) {
                    self.assets.insert(id, AssetState::Resolved);
                }
            }
        } else if !self.pending_additions.is_empty() {
            let changes = data
                .price_changes
                .iter()
                .flatten()
                .filter_map(|change| change.asset_id.as_ref());
            for id in data.asset_id.iter().chain(changes) {
                if let Some(id) = self.pending_additions.take(id) {
                    self.assets.insert(id, AssetState::Active);
                }
            }
        }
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
                return Poll::Ready(Some(Ok(StreamMessage::Market { data })));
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
                        let batch = serde_json::from_str::<Vec<BookMessage>>(&text)?;
                        // Observe the whole frame now: queued events cannot confirm
                        // a subscription added between polls of the same batch.
                        for data in &batch {
                            self.observe_market_event(data);
                        }
                        self.pending = batch.into_iter();
                        continue;
                    }
                    let data = serde_json::from_str(&text)?;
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

    use futures::StreamExt;
    use serde_json::Value;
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
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut stream, mut peer) = market_pair().await;
            peer.send(WsMessage::Text(
                r#"[{"event_type":"market_resolved","assets_ids":["a"]},
                    {"event_type":"book","asset_id":"b"}]"#
                    .into(),
            ))
            .await
            .unwrap();
            let StreamMessage::Market { data } = stream.next().await.unwrap().unwrap() else {
                panic!("expected resolution");
            };
            assert_eq!(data.assets_ids, ["a"]);

            // Keep TCP open so the update can flush after the peer sent its close.
            peer.close(Some(CloseFrame {
                code: 1000.into(),
                reason: "All subscribed assets resolved".into(),
            }))
            .await
            .unwrap();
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
    async fn only_peer_evidence_for_each_addition_allows_a_resolved_close() {
        for (event, reason, expected) in [
            (
                r#"{"event_type":"book","asset_id":"a"}"#,
                "All subscribed assets resolved",
                CloseDisposition::Retry,
            ),
            (
                r#"{"event_type":"book","asset_id":"b"}"#,
                "All subscribed assets resolved",
                CloseDisposition::Resolved,
            ),
            (
                r#"{"event_type":"price_change","price_changes":[
                    {"asset_id":"b","side":"BUY","price":"0.1","size":"1"}]}"#,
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
