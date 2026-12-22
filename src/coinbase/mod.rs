//! Coinbase Exchange WebSocket integration
//!
//! This module provides high-performance level2 orderbook streaming from
//! Coinbase Exchange. It uses the same optimizations as the rest of polyfill-rs:
//!
//! - SIMD-accelerated JSON parsing (via simd_json)
//! - Fixed-point integer arithmetic for orderbook operations
//! - Automatic reconnection with exponential backoff
//! - Local orderbook state management
//!
//! `subscribe_batch()` uses the `level2_batch` channel: 50ms batches, no credentials needed.
//! Drop the stream to stop.
//!
//! After a snapshot or update, `stream.spot("BTC-USD")` exposes exact decimal
//! levels independently of the four-place `OrderBook` projection. Check
//! `SpotObservation::is_fresh` before use and reset continuity when `snapshot_id`
//! changes. During reconnect the stream exposes `SpotState::Gap`.
//!
//! # Errors
//!
//! Do not stop at the first `Err`. A lost connection yields one
//! `StreamErrorKind::ConnectionLost`: record the gap, discard any prior quote and poll again to
//! reconnect. Any other error is final. `None` means the stream has ended, so a loop that
//! handles every `Err` as a gap and stops at `None` is always correct. If your own `connect` or
//! `subscribe_batch` call is refused with a Retry-After, polling returns `None` until you wait
//! and call it again.
//! `ReconnectConfig::max_retries` limits the attempts after each loss, and how many of them in a
//! row the server may answer by rejecting the subscription.
//!
//! # Example
//!
//! ```rust,no_run
//! use futures::StreamExt;
//! use polyfill_rs::coinbase::{CoinbaseStream, Message};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut stream = CoinbaseStream::new(vec!["BTC-USD".to_string()]);
//!     stream.connect().await?;
//!     stream.subscribe_batch().await?;
//!
//!     while let Some(message) = stream.next().await {
//!         match message {
//!             Err(error) => eprintln!("Feed gap: {error}"),
//!             Ok(Message::Snapshot(_)) => println!("Received a new orderbook snapshot"),
//!             Ok(Message::L2Update(_)) => {
//!                 if let Some(book) = stream.book("BTC-USD") {
//!                     if let Some(bid) = book.best_bid() {
//!                         println!("Best bid: {} @ {}", bid.size, bid.price);
//!                     }
//!                 }
//!             }
//!             Ok(_) => {}
//!         }
//!     }
//!     eprintln!("Stream ended");
//!
//!     Ok(())
//! }
//! ```

pub mod decode;
pub mod stream;
pub mod types;

// Re-export main types for convenience
pub use stream::{CoinbaseStream, DEFAULT_URL};
pub use types::{
    ErrorMessage, Heartbeat, L2Update, Match, Message, Snapshot, SpotObservation, SpotSource,
    SpotState, Subscribe, Subscriptions,
};
