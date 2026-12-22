//! Coinbase WebSocket message types
//!
//! Types for the Coinbase Exchange level2 orderbook feed.

use crate::types::BookLevel;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Venue that supplied the spot book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotSource {
    /// Coinbase Exchange level two.
    Coinbase,
}

/// Latest exact two-sided spot quote, or no usable book in this connection.
#[derive(Debug, Clone)]
pub enum SpotState<'a> {
    /// Awaiting a snapshot, disconnected, or missing a valid spread.
    Gap,
    /// Synchronized book. Check its age separately before using it.
    Live(SpotObservation<'a>),
}

/// Top of book after applying a snapshot or a complete batch of changes.
#[derive(Debug, Clone)]
pub struct SpotObservation<'a> {
    /// Origin of this quote.
    pub source: SpotSource,
    /// Coinbase product, e.g. `BTC-USD`.
    pub product_id: &'a str,
    /// Highest bid, retaining the exchange's decimal price and size.
    pub bid: BookLevel,
    /// Lowest ask, retaining the exchange's decimal price and size.
    pub ask: BookLevel,
    /// Exchange batch timestamp; snapshots carry no exchange time.
    pub exchange_time: Option<DateTime<Utc>>,
    /// Local receipt time, before decoding.
    pub observed_at: DateTime<Utc>,
    /// Stream-local snapshot number. Never bridge samples across a change.
    pub snapshot_id: u64,
}

impl SpotObservation<'_> {
    /// Returns whether both receipt and any known exchange time are within
    /// `max_age` of `now` (inclusive). Future timestamps fail closed.
    pub fn is_fresh(&self, now: DateTime<Utc>, max_age: std::time::Duration) -> bool {
        let recent = |time: DateTime<Utc>| {
            now.signed_duration_since(time)
                .to_std()
                .is_ok_and(|age| age <= max_age)
        };
        recent(self.observed_at) && self.exchange_time.is_none_or(recent)
    }
}

/// WebSocket subscription message
#[derive(Debug, Clone, Serialize)]
pub struct Subscribe {
    #[serde(rename = "type")]
    pub type_: &'static str,
    pub product_ids: Vec<String>,
    pub channels: Vec<&'static str>,
}

impl Subscribe {
    /// Create a level2_batch subscription for the given products
    /// This delivers updates in 50ms batches and does NOT require authentication
    pub fn level2_batch(product_ids: Vec<String>) -> Self {
        Self {
            type_: "subscribe",
            product_ids,
            channels: vec!["level2_batch", "heartbeat", "matches"],
        }
    }
}

/// Snapshot message - initial orderbook state
/// Received immediately after subscribing
#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    pub product_id: String,
    /// Array of [price, size] tuples
    pub bids: Vec<(String, String)>,
    /// Array of [price, size] tuples
    pub asks: Vec<(String, String)>,
}

/// L2 update message - incremental changes
/// Received after the initial snapshot
#[derive(Debug, Clone, Deserialize)]
pub struct L2Update {
    pub product_id: String,
    /// ISO 8601 timestamp
    pub time: String,
    /// Array of [side, price, size] tuples
    /// side is "buy" or "sell"
    /// size of "0" means remove the level
    pub changes: Vec<(String, String, String)>,
}

/// Heartbeat message - connection keep-alive
#[derive(Debug, Clone, Deserialize)]
pub struct Heartbeat {
    pub product_id: Option<String>,
    pub sequence: Option<u64>,
    pub time: Option<String>,
}

/// Subscriptions confirmation message
#[derive(Debug, Clone, Deserialize)]
pub struct Subscriptions {
    pub channels: Vec<SubscribedChannel>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubscribedChannel {
    pub name: String,
    pub product_ids: Vec<String>,
}

/// Match/trade message from the matches channel
#[derive(Debug, Clone, Deserialize)]
pub struct Match {
    pub trade_id: u64,
    pub product_id: String,
    pub time: String,
    pub size: String,
    pub price: String,
    pub side: String,
}

/// Error message from Coinbase
#[derive(Debug, Clone, Deserialize)]
pub struct ErrorMessage {
    pub message: String,
    pub reason: Option<String>,
}

/// Parsed Coinbase WebSocket message
#[derive(Debug, Clone)]
pub enum Message {
    Snapshot(Snapshot),
    L2Update(L2Update),
    Match(Match),
    Heartbeat(Heartbeat),
    Subscriptions(Subscriptions),
    Error(ErrorMessage),
}
