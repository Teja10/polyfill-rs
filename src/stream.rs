//! Types shared by WebSocket streams, and Polymarket market-channel messages.
//!
//! Connect with [`crate::transport::WsTransport`] and decode the text frames of
//! `wss://ws-subscriptions-clob.polymarket.com/ws/market` as [`BookMessage`].

use crate::errors::Result;
use crate::transport::WsTransport;
use chrono::Utc;
use futures::Future;
use std::pin::Pin;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_changes_decode_and_serialize_as_price_changes() {
        let message: BookMessage = serde_json::from_str(
            r#"{"event_type":"price_change","asset_id":"a","changes":[
                {"side":"BUY","price":"0.08","size":"0"}]}"#,
        )
        .unwrap();
        let data = serde_json::to_value(message).unwrap();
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
}
