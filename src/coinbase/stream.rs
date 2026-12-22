//! Coinbase WebSocket stream for level2 orderbook data
//!
//! High-performance WebSocket implementation for Coinbase Exchange orderbook
//! with automatic reconnection and local orderbook state management.

use crate::book::OrderBook;
use crate::coinbase::decode::{
    exact_level, known_type, parse_message_value, parse_side, quantity_units,
};
use crate::coinbase::types::{Message, SpotObservation, SpotSource, SpotState, Subscribe};
use crate::decode::fast_parse::parse_json_fast;
use crate::errors::{PolyfillError, Result, StreamErrorKind};
use crate::stream::{ConnectionState, ReconnectConfig, StreamStats};
use crate::transport::{RawMessage, WsTransport};
use crate::types::{decimal_to_price, BookLevel, Side};
use chrono::{DateTime, Utc};
use futures::Stream;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::time::{Instant, Sleep};
use tracing::{error, info, warn};

/// One product's levels, keyed by exact price and projected onto the fixed-point book.
///
/// Exact sizes are kept because several prices can share one projected tick, and because the
/// best level can be too small to appear in the projection.
struct ProductBook {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    /// `timestamp` is the receipt time of the last snapshot or nonempty batch.
    projection: OrderBook,
    exchange_time: Option<DateTime<Utc>>,
    snapshot_id: u64,
}

impl ProductBook {
    /// Replace the size at one exact price; zero removes it. Rejects malformed, nonpositive
    /// or unrepresentable values before changing anything.
    fn apply(&mut self, side: Side, price: &str, size: &str) -> Result<()> {
        let (price, size) = exact_level(price, size)?;
        let units = quantity_units(size)?;
        let levels = match side {
            Side::BUY => &mut self.bids,
            Side::SELL => &mut self.asks,
        };
        let previous = if size.is_zero() {
            levels.remove(&price)
        } else {
            levels.insert(price, size)
        };
        // Prices too large for a book tick stay available through the exact quote only.
        if let Ok(tick) = decimal_to_price(price) {
            let previous = previous.map_or(Ok(0), quantity_units)?;
            self.projection.adjust_level(side, tick, units - previous);
        }
        Ok(())
    }

    fn quote(&self) -> Option<SpotObservation<'_>> {
        let (&bid, &bid_size) = self.bids.last_key_value()?;
        let (&ask, &ask_size) = self.asks.first_key_value()?;
        (bid < ask).then_some(SpotObservation {
            source: SpotSource::Coinbase,
            product_id: &self.projection.token_id,
            bid: BookLevel {
                price: bid,
                size: bid_size,
            },
            ask: BookLevel {
                price: ask,
                size: ask_size,
            },
            exchange_time: self.exchange_time,
            observed_at: self.projection.timestamp,
            snapshot_id: self.snapshot_id,
        })
    }
}

/// Default Coinbase Exchange WebSocket URL
pub const DEFAULT_URL: &str = "wss://ws-feed.exchange.coinbase.com";

/// How long a subscription may go without a snapshot of every product. PolyBolt allows the same.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

/// Coinbase level2 WebSocket stream
///
/// Maintains local orderbook state that is automatically updated from
/// the WebSocket feed. Provides the same performance optimizations as
/// the rest of polyfill-rs (fixed-point integers, SIMD parsing).
///
/// # Errors while polling
/// * `ConnectionLost`: the socket closed, failed or went silent, a frame was invalid, a snapshot
///   did not arrive within 10 seconds of subscribing, or the server sent an error after an
///   earlier snapshot. Each loss yields this error once and clears the books. Record the gap and
///   poll again: the stream backs off, reconnects, resubscribes and delivers a new snapshot.
/// * Any other error is final, and the next poll returns `None`. The server rejected the first
///   subscription or `max_retries` resubscriptions in a row, or reconnecting ran out of attempts.
///   A refused upgrade uses up one attempt whatever its status: this feed sends no credentials,
///   so a 401 or 403 is not a verdict on them.
pub struct CoinbaseStream {
    /// WebSocket transport
    transport: WsTransport,
    subscription: Subscribe,
    books: HashMap<String, ProductBook>,
    snapshot_id: u64,
    max_depth: usize,
    connection_state: ConnectionState,
    /// When the subscription was sent on the current connection.
    subscribed_at: Option<Instant>,
    /// Resubscriptions that the server rejected since every product last had a snapshot.
    rejections: u32,
    idle_timer: Option<Pin<Box<Sleep>>>,
}

impl CoinbaseStream {
    /// Create a new Coinbase stream for the given product IDs
    ///
    /// # Example
    /// ```rust,no_run
    /// use polyfill_rs::coinbase::CoinbaseStream;
    ///
    /// let stream = CoinbaseStream::new(vec!["BTC-USD".to_string()]);
    /// ```
    pub fn new(product_ids: Vec<String>) -> Self {
        Self::with_url(DEFAULT_URL, product_ids)
    }

    /// Create a new Coinbase stream with a custom URL
    pub fn with_url(url: &str, product_ids: Vec<String>) -> Self {
        Self {
            transport: WsTransport::new(url),
            subscription: Subscribe::level2_batch(product_ids),
            books: HashMap::new(),
            snapshot_id: 0,
            max_depth: 100,
            connection_state: ConnectionState::Connected,
            subscribed_at: None,
            rejections: 0,
            idle_timer: None,
        }
    }

    /// Set how many of the best levels per side each [`Self::book`] returns
    pub fn with_max_depth(mut self, depth: usize) -> Self {
        self.max_depth = depth;
        for product in self.books.values_mut() {
            product.projection.max_depth = depth;
        }
        self
    }

    /// Return the stream with `config` applied, measuring the new heartbeat
    /// timeout from the last activity on an existing connection. A pending
    /// reconnect keeps its retry budget and Retry-After delay. New retry
    /// settings apply to the next reconnect cycle.
    pub fn with_reconnect_config(mut self, config: ReconnectConfig) -> Self {
        self.transport = self.transport.with_reconnect_config(config);
        self.idle_timer = None;
        self
    }

    /// Connect to the WebSocket, returning any handshake error. A response with
    /// a retry delay stops automatic retries. Honor the returned delay before
    /// explicitly connecting again.
    pub async fn connect(&mut self) -> Result<()> {
        self.invalidate();
        self.connection_state = ConnectionState::Connected;
        self.transport.connect().await.inspect_err(|error| {
            if matches!(
                error,
                PolyfillError::Api {
                    retry_after: Some(_),
                    ..
                }
            ) {
                self.connection_state = ConnectionState::Failed;
            }
        })
    }

    fn invalidate(&mut self) {
        self.transport.disconnect();
        self.books.clear();
        self.subscribed_at = None;
        self.idle_timer = None;
    }

    /// Subscribe to level2_batch orderbook updates (no authentication required), connecting
    /// first if needed.
    ///
    /// Delivers updates in 50ms batches. If the server rejects the subscription before the first
    /// snapshot, the stream yields `SubscriptionFailed` once and ends. A rejection while it
    /// resubscribes after a loss is another loss, until `max_retries` of them in a row end it.
    ///
    /// # Errors
    /// Returns a [`Self::connect`] error, or `ConnectionLost` if the request cannot be sent.
    pub async fn subscribe_batch(&mut self) -> Result<()> {
        if !self.transport.is_connected() {
            self.connect().await?;
        }
        self.transport
            .send(&self.subscription)
            .await
            .inspect_err(|_| self.invalidate())?;
        self.subscribed_at = Some(Instant::now());
        // An armed timer can be later than the snapshot deadline.
        self.idle_timer = None;
        Ok(())
    }

    /// Returns the exact quote for `product_id`, or a gap until a valid
    /// two-sided book exists on the current connection.
    pub fn spot(&self, product_id: &str) -> SpotState<'_> {
        self.books
            .get(product_id)
            .and_then(ProductBook::quote)
            .map_or(SpotState::Gap, SpotState::Live)
    }

    /// Returns the fixed-point book for `product_id` after its snapshot.
    pub fn book(&self, product_id: &str) -> Option<&OrderBook> {
        self.books
            .get(product_id)
            .map(|product| &product.projection)
    }

    /// Check if we have received the initial snapshot for a product
    pub fn has_snapshot(&self, product_id: &str) -> bool {
        self.books.contains_key(product_id)
    }

    /// Check if the stream is connected
    pub fn is_connected(&self) -> bool {
        self.transport.is_connected()
    }

    /// Get connection statistics
    pub fn get_stats(&self) -> &StreamStats {
        self.transport.stats()
    }

    fn handle_message(
        &mut self,
        mut bytes: Vec<u8>,
        observed_at: DateTime<Utc>,
    ) -> Result<Option<Message>> {
        let mut frame_type = None;
        let applied = parse_json_fast(&mut bytes).and_then(|value| {
            frame_type = known_type(&value);
            self.apply_message(parse_message_value(value)?, observed_at)
        });
        match applied {
            Ok(Some(Message::Error(error))) => {
                self.transport.stats_mut().errors += 1;
                // Debug formatting escapes the peer's text.
                warn!("Coinbase sent an error: {error:?}");
                if self.may_recover() {
                    return Err(self.lose_connection());
                }
                self.invalidate();
                self.connection_state = ConnectionState::Failed;
                Err(PolyfillError::stream(
                    "Coinbase rejected the subscription",
                    StreamErrorKind::SubscriptionFailed,
                ))
            },
            Ok(message) => Ok(message),
            Err(_) => {
                self.transport.stats_mut().errors += 1;
                // Never log the decode error: it can quote text chosen by the peer.
                warn!(
                    "Invalid Coinbase frame: {}",
                    frame_type.unwrap_or("unknown type")
                );
                Err(self.lose_connection())
            },
        }
    }

    /// Return whether to reconnect after a server error, counting a rejected resubscription.
    fn may_recover(&mut self) -> bool {
        if self.snapshot_id == 0 {
            return false;
        }
        // On a live subscription the error announces a disconnect, such as of a slow consumer.
        if self.snapshot_deadline().is_none() {
            return true;
        }
        // Each handshake starts a new retry budget, so a permanent rejection needs its own count.
        self.rejections += 1;
        self.rejections < self.transport.reconnect_config().max_retries
    }

    fn apply_message(
        &mut self,
        message: Message,
        observed_at: DateTime<Utc>,
    ) -> Result<Option<Message>> {
        match &message {
            Message::Snapshot(snapshot) => {
                let id = &snapshot.product_id;
                if !self.subscription.product_ids.contains(id) {
                    return Ok(None);
                }
                self.snapshot_id += 1;
                let mut product = ProductBook {
                    bids: BTreeMap::new(),
                    asks: BTreeMap::new(),
                    projection: OrderBook::new(id.clone(), self.max_depth),
                    exchange_time: None,
                    snapshot_id: self.snapshot_id,
                };
                for (side, levels) in [(Side::BUY, &snapshot.bids), (Side::SELL, &snapshot.asks)] {
                    for (price, size) in levels {
                        product.apply(side, price, size)?;
                    }
                }
                product.projection.timestamp = observed_at;
                self.books.insert(id.clone(), product);
                if self.snapshot_deadline().is_none() {
                    self.rejections = 0;
                }
            },
            Message::L2Update(update) => {
                let Some(product) = self.books.get_mut(&update.product_id) else {
                    // Do not emit a book update that callers cannot resolve.
                    return Ok(None);
                };
                let time = DateTime::parse_from_rfc3339(&update.time)
                    .map_err(|e| {
                        PolyfillError::parse(format!("Invalid Coinbase batch time: {e}"), None)
                    })?
                    .with_timezone(&Utc);
                if update.changes.is_empty() {
                    return Ok(None);
                }
                for (side, price, size) in &update.changes {
                    product.apply(parse_side(side)?, price, size)?;
                }
                product.exchange_time = Some(time);
                product.projection.timestamp = observed_at;
            },
            Message::Heartbeat(_)
            | Message::Subscriptions(_)
            | Message::Match(_)
            | Message::Error(_) => {},
        }
        Ok(Some(message))
    }

    /// Clear the books, schedule a reconnect and return the one error that reports the loss.
    fn lose_connection(&mut self) -> PolyfillError {
        self.invalidate();
        // The boxed future outlives this call, so it must own the transport. The placeholder
        // answers `get_stats` and holds configuration changes until the transport returns.
        let mut placeholder = WsTransport::new(self.transport.url())
            .with_reconnect_config(self.transport.reconnect_config().clone());
        *placeholder.stats_mut() = self.transport.stats().clone();
        let mut transport = std::mem::replace(&mut self.transport, placeholder);
        let subscription = self.subscription.clone();
        self.connection_state = ConnectionState::Reconnecting(Box::pin(async move {
            let result = transport.reconnect().await;
            if result.is_ok() && transport.send(&subscription).await.is_err() {
                // The next poll finds no socket and reports this as another loss.
                transport.disconnect();
            }
            (transport, result)
        }));
        PolyfillError::stream(
            "Coinbase connection lost; awaiting a new snapshot",
            StreamErrorKind::ConnectionLost,
        )
    }

    /// When the current subscription times out, unless every product has its snapshot.
    fn snapshot_deadline(&self) -> Option<Instant> {
        let subscribed_at = self.subscribed_at?;
        let mut products = self.subscription.product_ids.iter();
        products
            .any(|id| !self.books.contains_key(id))
            .then(|| subscribed_at + SNAPSHOT_TIMEOUT)
    }

    // A silent socket never wakes poll_next. Arm a real deadline, reusing
    // the same timer and moving it only when the old deadline fires.
    fn timed_out(&mut self, cx: &mut Context<'_>) -> bool {
        let timeout = self.transport.reconnect_config().heartbeat_timeout;
        let silence_deadline = self
            .transport
            .last_activity()
            .and_then(|last| last.checked_add(timeout))
            .map(Instant::from_std);
        let deadlines = silence_deadline.into_iter().chain(self.snapshot_deadline());
        let Some(deadline) = deadlines.min() else {
            return false;
        };
        let timer = self
            .idle_timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
        while Instant::now() < deadline {
            if timer.as_mut().poll(cx).is_pending() {
                return false;
            }
            timer.as_mut().reset(deadline);
        }
        true
    }
}

impl Stream for CoinbaseStream {
    type Item = Result<Message>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match &mut self.connection_state {
                ConnectionState::Failed => return Poll::Ready(None),
                ConnectionState::Reconnecting(future) => {
                    let (transport, result) = std::task::ready!(future.as_mut().poll(cx));
                    let config = self.transport.reconnect_config().clone();
                    self.transport = transport.with_reconnect_config(config);
                    if let Err(e) = result {
                        error!("Coinbase reconnection failed permanently: {}", e);
                        self.connection_state = ConnectionState::Failed;
                        return Poll::Ready(Some(Err(e)));
                    }
                    self.connection_state = ConnectionState::Connected;
                    self.subscribed_at = Some(Instant::now());
                },
                ConnectionState::Connected => {},
            }

            if self.transport.is_connected() && self.timed_out(cx) {
                let awaiting_snapshot = self.snapshot_deadline().is_some();
                warn!(awaiting_snapshot, "Coinbase connection timed out");
                return Poll::Ready(Some(Err(self.lose_connection())));
            }
            let Poll::Ready(received) = std::pin::pin!(self.transport.recv()).poll(cx) else {
                // Do not disconnect: the transport still owns the close and its deadline.
                if self.transport.is_closing() {
                    self.books.clear();
                }
                return Poll::Pending;
            };
            let bytes = match received {
                Some(Ok(RawMessage::Text(text))) => text.into_bytes(),
                Some(Ok(RawMessage::Binary(bytes))) => bytes,
                Some(Ok(RawMessage::Close(_))) | None => {
                    info!("Coinbase WebSocket closed");
                    return Poll::Ready(Some(Err(self.lose_connection())));
                },
                Some(Err(e)) => {
                    warn!("Coinbase WebSocket error: {e}");
                    return Poll::Ready(Some(Err(self.lose_connection())));
                },
            };
            let observed_at = self
                .transport
                .stats()
                .last_message_time
                .expect("recv timestamps every text and binary message");
            if let Some(message) = self.handle_message(bytes, observed_at).transpose() {
                return Poll::Ready(Some(message));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::tests::cut_reply;
    use crate::transport::tests::{accept, backpressure_close, reject_upgrade, run, Logs};
    use crate::types::SocketClose;
    use futures::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{tungstenite::Message as Frame, WebSocketStream};

    const BTC: &str = "BTC-USD";
    const SNAPSHOT: &str = r#"{"type":"snapshot","product_id":"BTC-USD",
        "bids":[["99999.01","0.00000001"],["99999.00","1.23456789"]],
        "asks":[["100000.02","0.00000009"]]}"#;
    const UPDATE: &str = r#"{"type":"l2update","product_id":"BTC-USD",
        "time":"2026-01-01T00:00:00.123456789Z",
        "changes":[["buy","99999.01","0"],["sell","100000.01","0.00000002"]]}"#;

    fn live(stream: &CoinbaseStream) -> SpotObservation<'_> {
        let SpotState::Live(quote) = stream.spot(BTC) else {
            panic!("expected quote")
        };
        quote
    }

    #[test]
    fn exact_levels_and_freshness_follow_only_book_frames() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]).with_max_depth(1);
        let exchange: DateTime<Utc> = "2026-01-01T00:00:00.123456789Z".parse().unwrap();
        let age = Duration::from_millis(100);
        let receipt = exchange + age;
        stream.handle_message(SNAPSHOT.into(), receipt).unwrap();
        let quote = live(&stream);
        assert_eq!(quote.source, SpotSource::Coinbase);
        assert_eq!(quote.exchange_time, None);
        assert_eq!(quote.bid.size, Decimal::new(1, 8));
        assert!(quote.is_fresh(receipt + age, age));
        assert!(!quote.is_fresh(exchange, age));

        stream.handle_message(UPDATE.into(), receipt).unwrap();
        stream
            .handle_message(br#"{"type":"heartbeat"}"#.to_vec(), receipt + age)
            .unwrap();
        let quote = live(&stream);
        assert_eq!(quote.exchange_time, Some(exchange));
        assert_eq!(quote.observed_at, receipt);
        assert_eq!(quote.bid.size, Decimal::new(123456789, 8));
        assert_eq!(quote.ask.price, Decimal::new(10000001, 2));
        assert_eq!(quote.ask.size, Decimal::new(2, 8));
        assert!(quote.is_fresh(receipt, age));
        assert!(!quote.is_fresh(receipt + Duration::from_nanos(1), age));
    }

    fn change(stream: &mut CoinbaseStream, changes: &str) {
        let frame = format!(
            r#"{{"type":"l2update","product_id":"BTC-USD",
            "time":"2026-01-01T00:00:00Z","changes":[{changes}]}}"#
        );
        stream
            .handle_message(frame.into_bytes(), DateTime::UNIX_EPOCH)
            .unwrap();
    }

    #[test]
    fn depth_changes_preserve_the_last_book_observation() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let snapshot_at = DateTime::UNIX_EPOCH;
        stream.handle_message(SNAPSHOT.into(), snapshot_at).unwrap();
        assert_eq!(stream.book(BTC).unwrap().timestamp, snapshot_at);

        stream = stream.with_max_depth(0);
        assert_eq!(stream.book(BTC).unwrap().timestamp, snapshot_at);
        let update_at = snapshot_at + Duration::from_secs(1);
        stream.handle_message(UPDATE.into(), update_at).unwrap();
        assert_eq!(stream.book(BTC).unwrap().timestamp, update_at);

        stream = stream.with_max_depth(1);
        let book = stream.book(BTC).unwrap();
        assert_eq!(book.timestamp, update_at);
        assert!(book.is_stale(Duration::from_secs(60)));
    }

    #[test]
    fn levels_beyond_the_depth_are_updated_and_reappear_on_both_sides() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]).with_max_depth(1);
        let snapshot = r#"{"type":"snapshot","product_id":"BTC-USD",
            "bids":[["1","1"],["2","2"]],"asks":[["4","4"],["3","3"]]}"#;
        stream
            .handle_message(snapshot.into(), DateTime::UNIX_EPOCH)
            .unwrap();
        let book = stream.book(BTC).unwrap();
        assert_eq!(book.bids(Some(2)).len(), 1);
        assert_eq!(book.asks(Some(2)).len(), 1);
        assert_eq!(book.best_bid().unwrap().price, Decimal::from(2));
        assert_eq!(book.best_ask().unwrap().price, Decimal::from(3));

        change(&mut stream, r#"["buy","1","7"],["sell","4","8"]"#);
        change(&mut stream, r#"["buy","2","0"],["sell","3","0"]"#);
        let book = stream.book(BTC).unwrap();
        assert_eq!(book.best_bid().unwrap().size, Decimal::from(7));
        assert_eq!(book.best_ask().unwrap().size, Decimal::from(8));
        stream = stream.with_max_depth(0);
        assert!(stream.book(BTC).unwrap().snapshot().bids.is_empty());
        assert_eq!(live(&stream).bid.price, Decimal::ONE);
        stream = stream.with_max_depth(1);
        assert_eq!(
            stream.book(BTC).unwrap().snapshot().bids[0].price,
            Decimal::ONE
        );
    }

    #[test]
    fn colliding_prices_replace_only_their_own_contribution() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]).with_max_depth(1);
        let snapshot = r#"{"type":"snapshot","product_id":"BTC-USD",
            "bids":[["0.10001","1"],["0.10002","2"]],"asks":[["1","1"]]}"#;
        stream
            .handle_message(snapshot.into(), DateTime::UNIX_EPOCH)
            .unwrap();
        let bid_size = |s: &CoinbaseStream| s.book(BTC).unwrap().best_bid().unwrap().size;
        assert_eq!(bid_size(&stream), Decimal::from(3));
        assert_eq!(live(&stream).bid.size, Decimal::from(2));
        change(
            &mut stream,
            r#"["buy","0.10001","4"],["buy","0.10001","4"]"#,
        );
        assert_eq!(bid_size(&stream), Decimal::from(6));
        change(&mut stream, r#"["buy","0.10002","0"]"#);
        assert_eq!(bid_size(&stream), Decimal::from(4));
        assert_eq!(live(&stream).bid.price, Decimal::new(10001, 5));
        change(&mut stream, r#"["buy","0.10001","0.00000001"]"#);
        assert!(stream.book(BTC).unwrap().best_bid().is_none());
        assert_eq!(live(&stream).bid.size, Decimal::new(1, 8));
    }

    #[test]
    fn the_last_duplicate_snapshot_price_wins_and_updates_replace_it() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let snapshot = r#"{"type":"snapshot","product_id":"BTC-USD",
            "bids":[["0.1","1"],["0.10000","2"]],
            "asks":[["1","3"],["1.00","0"],["2","0.00004"]]}"#;
        stream
            .handle_message(snapshot.into(), DateTime::UNIX_EPOCH)
            .unwrap();
        let book = stream.book(BTC).unwrap();
        assert_eq!(live(&stream).bid.size, Decimal::from(2));
        assert_eq!(book.best_bid().unwrap().size, Decimal::from(2));
        assert_eq!(live(&stream).ask.price, Decimal::from(2));
        assert_eq!(live(&stream).ask.size, Decimal::new(4, 5));
        assert!(book.best_ask().is_none());

        change(&mut stream, r#"["buy","0.10","4"],["sell","2","1"]"#);
        let book = stream.book(BTC).unwrap();
        assert_eq!(book.best_bid().unwrap().size, Decimal::from(4));
        assert_eq!(book.best_ask().unwrap().size, Decimal::ONE);
    }

    #[test]
    fn corrupt_batch_invalidates_both_books() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let now = DateTime::UNIX_EPOCH;
        // The last size exceeds the book's integer range.
        for size in ["-1", "bad", "461168601842739"] {
            stream.handle_message(SNAPSHOT.into(), now).unwrap();
            let bad = UPDATE.replace("0.00000002", size);
            assert!(stream.handle_message(bad.into_bytes(), now).is_err());
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.books.is_empty());
            assert!(stream.handle_message(UPDATE.into(), now).unwrap().is_none());
            assert!(!stream.has_snapshot(BTC));
        }
    }

    #[test]
    fn invalid_frame_warnings_name_the_type_without_quoting_the_peer() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let now = DateTime::UNIX_EPOCH;
        let logs = Logs::capture();
        for frame in [
            r#"{"type":"snapshot","product_id":"forged"}"#,
            r#"{"type":"l2update","product_id":"BTC-USD","time":"2026-01-01T00:00:00Z",
                "changes":[["forged","1","1"]]}"#,
            r#"{"kind":"forged"}"#,
        ] {
            stream.handle_message(SNAPSHOT.into(), now).unwrap();
            assert!(stream.handle_message(frame.into(), now).is_err());
        }
        let text = logs.text();
        for name in ["snapshot", "l2update", "unknown type"] {
            let warning = format!("Invalid Coinbase frame: {name}\n");
            assert!(text.contains(&warning), "{text}");
        }
        assert!(!text.contains("forged"), "{text}");
    }

    #[test]
    fn empty_batches_require_valid_time_without_refreshing_the_quote() {
        const EMPTY: &str = r#"{"type":"l2update","product_id":"BTC-USD",
            "time":"2026-01-01T00:00:01Z","changes":[]}"#;
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let receipt = DateTime::UNIX_EPOCH;
        let later = receipt + Duration::from_secs(1);
        stream.handle_message(SNAPSHOT.into(), receipt).unwrap();
        stream.handle_message(UPDATE.into(), receipt).unwrap();
        let exchange_time = live(&stream).exchange_time;

        assert!(stream
            .handle_message(EMPTY.into(), later)
            .unwrap()
            .is_none());
        let quote = live(&stream);
        assert_eq!(quote.exchange_time, exchange_time);
        assert_eq!(quote.observed_at, receipt);
        assert_eq!(quote.ask.size, Decimal::new(2, 8));
        assert!(stream.book(BTC).is_some());

        let malformed = EMPTY.replace("2026-01-01T00:00:01Z", "invalid");
        let result = stream.handle_message(malformed.into_bytes(), later);
        assert!(is_loss(result.transpose()));
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books.is_empty());
    }

    fn is_loss(item: Option<Result<Message>>) -> bool {
        matches!(
            item,
            Some(Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            }))
        )
    }

    fn is_snapshot(item: Option<Result<Message>>) -> bool {
        matches!(item, Some(Ok(Message::Snapshot(_))))
    }

    /// An unconnected stream and the local server it will connect to.
    async fn local() -> (TcpListener, CoinbaseStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
        (listener, stream)
    }

    /// Assert that `stream` yields nothing and makes its next attempt only after `wait`.
    async fn assert_retry_waits(
        stream: &mut CoinbaseStream,
        listener: &TcpListener,
        wait: Duration,
    ) {
        tokio::time::pause();
        tokio::select! {
            result = stream.next() => panic!("retry finished early: {result:?}"),
            _ = listener.accept() => panic!("retried before {wait:?}"),
            _ = tokio::time::sleep(wait - Duration::from_secs(1)) => {},
        }
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        tokio::select! {
            result = stream.next() => panic!("retry finished early: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(3), listener.accept()) => {
                result.unwrap().unwrap();
            },
        }
    }

    #[tokio::test]
    async fn denied_upgrades_are_logged_and_retried_like_any_other_refusal() {
        let (listener, stream) = local().await;
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: u32::MAX,
            base_delay: Duration::ZERO,
            ..ReconnectConfig::default()
        });
        // This reply has no Retry-After, so the stream may reconnect by itself.
        let result = run(cut_reply(&listener, 403), stream.subscribe_batch()).await;
        assert!(matches!(
            result,
            Err(PolyfillError::Api { status: 403, .. })
        ));

        let server = async {
            for status in [401, 403] {
                reject_upgrade(&listener, status, 0).await;
            }
            let mut peer = accept(&listener).await;
            peer.next().await.unwrap().unwrap();
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        };
        let client = async {
            let logs = Logs::capture();
            assert!(is_loss(stream.next().await));
            assert!(is_snapshot(stream.next().await));
            let text = logs.text();
            assert!(text.contains("(401)") && text.contains("(403)"), "{text}");
            assert!(!text.contains("untrusted"), "{text}");
        };
        run(server, client).await;
    }

    #[tokio::test]
    async fn explicit_subscription_throttle_stops_polling_until_explicit_retry() {
        let (listener, mut stream) = local().await;
        let result = run(reject_upgrade(&listener, 429, 60), stream.subscribe_batch()).await;
        assert!(matches!(
            result,
            Err(PolyfillError::Api {
                status: 429,
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(60)
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn reconfiguration_preserves_automatic_retry_after() {
        let (listener, stream) = local().await;
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 2,
            base_delay: Duration::ZERO,
            ..ReconnectConfig::default()
        });
        assert!(is_loss(stream.next().await));
        let server = reject_upgrade(&listener, 429, 60);
        tokio::select! {
            result = stream.next() => panic!("retry finished early: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(3), server) => result.unwrap(),
        }
        stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 0,
            ..ReconnectConfig::default()
        });
        assert_retry_waits(&mut stream, &listener, Duration::from_secs(60)).await;
    }

    #[tokio::test]
    async fn early_closes_yield_one_error_each_and_delay_the_second_retry() {
        let (listener, stream) = local().await;
        // Longer than the test timeout, so waiting before the first retry would fail.
        let base_delay = Duration::from_secs(30);
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            base_delay,
            ..ReconnectConfig::default()
        });
        let server = async {
            for _ in 0..2 {
                let mut peer = accept(&listener).await;
                peer.next().await.unwrap().unwrap();
                peer.close(None).await.unwrap();
                assert_eq!(peer.next().await.unwrap().unwrap(), Frame::Close(None));
            }
        };
        let client = async {
            stream.subscribe_batch().await.unwrap();
            for reconnects in 0..2 {
                assert!(is_loss(stream.next().await));
                assert_eq!(stream.get_stats().reconnect_count, reconnects);
            }
        };
        run(server, client).await;

        assert_retry_waits(&mut stream, &listener, base_delay).await;
    }

    #[tokio::test]
    async fn exhausted_reconnect_returns_the_last_rejection_and_ends() {
        let (listener, stream) = local().await;
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 1,
            ..ReconnectConfig::default()
        });
        stream
            .handle_message(SNAPSHOT.into(), DateTime::UNIX_EPOCH)
            .unwrap();
        assert!(is_loss(stream.next().await));
        assert!(stream.books.is_empty());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        let result = run(reject_upgrade(&listener, 429, 60), stream.next()).await;
        assert!(matches!(
            result,
            Some(Err(PolyfillError::Api {
                status: 429,
                retry_after: Some(delay),
                ..
            })) if delay == Duration::from_secs(60)
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn first_subscription_reuses_the_explicit_socket() {
        let (listener, mut stream) = local().await;
        let server = async {
            let mut peer = accept(&listener).await;
            peer.next().await.unwrap().unwrap();
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        };
        let client = async {
            stream.connect().await.unwrap();
            stream.subscribe_batch().await.unwrap();
            assert!(is_snapshot(stream.next().await));
        };
        run(server, client).await;
    }

    #[tokio::test]
    async fn an_error_after_a_snapshot_is_logged_and_retried_with_backoff() {
        let (listener, stream) = local().await;
        // Longer than the test timeout, so waiting before the first retry would fail.
        let base_delay = Duration::from_secs(30);
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            base_delay,
            ..ReconnectConfig::default()
        });
        let server = async {
            for reconnected in [false, true] {
                let mut peer = accept(&listener).await;
                peer.next().await.unwrap().unwrap();
                // The second error arrives before a snapshot, but the product once worked.
                if !reconnected {
                    peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
                }
                let error = r#"{"type":"error","message":"ErrSlowConsume\nforged"}"#;
                peer.send(Frame::Text(error.into())).await.unwrap();
                // The client must hang up by itself.
                assert!(!matches!(peer.next().await, Some(Ok(_))));
            }
        };
        let client = async {
            let logs = Logs::capture();
            stream.subscribe_batch().await.unwrap();
            assert!(is_snapshot(stream.next().await));
            for _ in 0..2 {
                assert!(is_loss(stream.next().await));
                assert!(stream.books.is_empty());
            }
            let text = logs.text();
            assert!(text.contains(r"ErrSlowConsume\nforged"), "{text}");
        };
        run(server, client).await;

        assert_retry_waits(&mut stream, &listener, base_delay).await;
    }

    #[tokio::test]
    async fn rejected_resubscriptions_use_up_the_retry_budget_until_a_snapshot() {
        let (listener, stream) = local().await;
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 2,
            base_delay: Duration::ZERO,
            ..ReconnectConfig::default()
        });
        let connections = [true, false, true, false, false];
        let server = async {
            for snapshot in connections {
                let mut peer = accept(&listener).await;
                peer.next().await.unwrap().unwrap();
                if snapshot {
                    peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
                }
                let error = r#"{"type":"error","message":"no"}"#;
                peer.send(Frame::Text(error.into())).await.unwrap();
                assert!(!matches!(peer.next().await, Some(Ok(_))));
            }
        };
        let client = async {
            stream.subscribe_batch().await.unwrap();
            for snapshot in &connections[..4] {
                if *snapshot {
                    assert!(is_snapshot(stream.next().await));
                }
                assert!(is_loss(stream.next().await));
            }
            assert!(matches!(
                stream.next().await,
                Some(Err(PolyfillError::Stream {
                    kind: StreamErrorKind::SubscriptionFailed,
                    ..
                }))
            ));
            assert!(stream.next().await.is_none());
        };
        run(server, client).await;
    }

    #[tokio::test]
    async fn heartbeats_do_not_extend_the_wait_for_a_snapshot() {
        let silence = ReconnectConfig::default().heartbeat_timeout;
        for (frame, limit) in [
            (r#"{"type":"heartbeat"}"#, SNAPSHOT_TIMEOUT),
            (SNAPSHOT, silence),
        ] {
            let (listener, mut stream) = local().await;
            let (connected, mut peer) = tokio::join!(stream.connect(), accept(&listener));
            connected.unwrap();
            // Arm the timer for the heartbeat timeout before subscribing.
            assert!(futures::poll!(stream.next()).is_pending());
            stream.subscribe_batch().await.unwrap();
            let start = Instant::now();
            peer.send(Frame::Text(frame.into())).await.unwrap();
            assert!(stream.next().await.unwrap().is_ok());

            // The peer stays silent, so the paused clock jumps to each armed deadline.
            tokio::time::pause();
            assert!(is_loss(stream.next().await));
            let waited = start.elapsed();
            assert!(waited > limit - Duration::from_secs(1), "{waited:?}");
            assert!(waited < limit + Duration::from_secs(1), "{waited:?}");
            tokio::time::resume();
        }
    }

    #[tokio::test]
    async fn rejected_product_ends_once_without_a_reconnect() {
        let (listener, mut stream) = local().await;
        let server = async {
            let mut peer = accept(&listener).await;
            peer.next().await.unwrap().unwrap();
            let denial = serde_json::json!({
                "type": "error", "message": "Invalid product ID", "reason": "untrusted rejection"
            });
            peer.send(Frame::Text(denial.to_string())).await.unwrap();
        };
        let client = async {
            stream.subscribe_batch().await.unwrap();
            let error = stream.next().await.unwrap().unwrap_err();
            assert!(!format!("{error:?}").contains("untrusted"));
            assert!(matches!(
                error,
                PolyfillError::Stream {
                    kind: StreamErrorKind::SubscriptionFailed,
                    ..
                }
            ));
            assert!(!stream.is_connected());
            assert!(stream.next().await.is_none());
        };
        run(server, client).await;
    }

    async fn stream_with_snapshot() -> (CoinbaseStream, WebSocketStream<TcpStream>) {
        let (listener, mut stream) = local().await;
        let (connected, mut peer) = tokio::join!(stream.connect(), accept(&listener));
        connected.unwrap();
        peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        assert!(is_snapshot(stream.next().await));
        assert!(stream.has_snapshot(BTC));
        assert!(matches!(stream.spot(BTC), SpotState::Live(_)));
        (stream, peer)
    }

    #[tokio::test]
    async fn pending_close_invalidates_both_books_before_acknowledgement() {
        let (mut stream, _peer) = stream_with_snapshot().await;
        let close = SocketClose {
            code: Some(1000),
            reason: String::new(),
        };
        backpressure_close(&mut stream.transport, close).await;
        assert!(futures::poll!(stream.next()).is_pending());
        assert!(stream.transport.is_closing());
        assert!(stream.books.is_empty());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));

        tokio::task::yield_now().await;
        assert!(is_loss(stream.next().await));
        assert!(!stream.transport.is_closing());
    }

    #[tokio::test]
    async fn shorter_heartbeat_timeout_wakes_an_already_connected_stream() {
        let (mut stream, _peer) = stream_with_snapshot().await;
        // Keep the peer silent: only the idle timer can wake the stream.
        tokio::time::pause();
        let last = Instant::from_std(stream.transport.last_activity().unwrap());
        let heartbeat_timeout = Duration::from_secs(5);
        stream = stream.with_reconnect_config(ReconnectConfig {
            heartbeat_timeout,
            ..ReconnectConfig::default()
        });
        assert!(futures::poll!(stream.next()).is_pending());
        assert_eq!(
            stream.idle_timer.as_ref().unwrap().deadline(),
            last + heartbeat_timeout
        );
        assert!(is_loss(stream.next().await));
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books.is_empty());
    }

    #[tokio::test]
    async fn reconnect_applies_configuration_changed_after_gap_to_next_cycle() {
        let (listener, stream) = local().await;
        let mut stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 1,
            ..ReconnectConfig::default()
        });
        assert!(is_loss(stream.next().await));

        let heartbeat_timeout = Duration::from_secs(5);
        stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 0,
            heartbeat_timeout,
            ..ReconnectConfig::default()
        });
        let server = async {
            let mut peer = accept(&listener).await;
            peer.next().await.unwrap().unwrap();
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        };
        let client = async {
            assert!(is_snapshot(stream.next().await));
            assert_eq!(
                stream.transport.reconnect_config().heartbeat_timeout,
                heartbeat_timeout
            );
            assert!(is_loss(stream.next().await));
            assert!(matches!(
                stream.next().await,
                Some(Err(PolyfillError::Stream {
                    kind: StreamErrorKind::ConnectionFailed,
                    ..
                }))
            ));
            assert!(stream.next().await.is_none());
        };
        run(server, client).await;
    }

    #[tokio::test]
    async fn reconnect_replays_channels_and_waits_for_snapshot() {
        let (listener, mut stream) = local().await;
        let server = async {
            for reconnect in [false, true] {
                let mut ws = accept(&listener).await;
                let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&request).unwrap(),
                    serde_json::json!({"type":"subscribe","product_ids":[BTC],
                        "channels":["level2_batch","heartbeat","matches"]})
                );
                if reconnect {
                    ws.send(Frame::Text(UPDATE.into())).await.unwrap();
                    ws.send(Frame::Text(r#"{"type":"heartbeat"}"#.into()))
                        .await
                        .unwrap();
                }
                ws.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
                ws.close(None).await.unwrap();
                if !reconnect {
                    assert_eq!(ws.next().await.unwrap().unwrap(), Frame::Close(None));
                }
            }
        };
        let client = async {
            stream.subscribe_batch().await.unwrap();
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(is_snapshot(stream.next().await));
            let first = live(&stream).snapshot_id;
            assert!(is_loss(stream.next().await));
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.books.is_empty());
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Heartbeat(_)))
            ));
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.book(BTC).is_none());
            assert!(stream.books.is_empty());
            assert!(is_snapshot(stream.next().await));
            assert_ne!(live(&stream).snapshot_id, first);
            assert_eq!(live(&stream).bid.size, Decimal::new(1, 8));
        };
        run(server, client).await;
    }
}
