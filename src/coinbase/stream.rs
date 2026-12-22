//! Coinbase WebSocket stream for level2 orderbook data
//!
//! High-performance WebSocket implementation for Coinbase Exchange orderbook
//! with automatic reconnection and local orderbook state management.

use crate::book::OrderBook;
use crate::coinbase::decode::{exact_level, parse_message, parse_side, quantity_units};
use crate::coinbase::types::{Message, SpotObservation, SpotSource, SpotState, Subscribe};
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

/// Coinbase level2 WebSocket stream
///
/// Maintains local orderbook state that is automatically updated from
/// the WebSocket feed. Provides the same performance optimizations as
/// the rest of polyfill-rs (fixed-point integers, SIMD parsing).
///
/// # Errors while polling
/// * `ConnectionLost`: the socket closed, failed or went silent, or a frame was invalid. Each
///   loss yields this error once and clears the books. Record the gap and poll again: the
///   stream backs off, reconnects, resubscribes and delivers a new snapshot.
/// * Any other error is final, and the next poll returns `None`. The server rejected the
///   subscription, or reconnecting was denied or ran out of attempts.
pub struct CoinbaseStream {
    /// WebSocket transport
    transport: WsTransport,
    subscription: Subscribe,
    books: HashMap<String, ProductBook>,
    snapshot_id: u64,
    max_depth: usize,
    connection_state: ConnectionState,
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

    /// Connect to the WebSocket, returning any handshake error. Authentication
    /// failures and responses with a retry delay stop automatic retries. Honor
    /// the returned delay before explicitly connecting again.
    pub async fn connect(&mut self) -> Result<()> {
        self.invalidate();
        self.connection_state = ConnectionState::Connected;
        self.transport.connect().await.inspect_err(|error| {
            if matches!(
                error,
                PolyfillError::Auth { .. }
                    | PolyfillError::RateLimit {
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
        self.idle_timer = None;
    }

    /// Subscribe to level2_batch orderbook updates (no authentication required), connecting
    /// first if needed.
    ///
    /// Delivers updates in 50ms batches. If the server rejects the subscription, the stream
    /// yields `SubscriptionFailed` once and ends.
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
            .inspect_err(|_| self.invalidate())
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
        let applied =
            parse_message(&mut bytes).and_then(|message| self.apply_message(message, observed_at));
        match applied {
            Ok(Some(Message::Error(_))) => {
                self.transport.stats_mut().errors += 1;
                // Replaying a rejected channel or product on a fresh socket would
                // bypass the handshake retry limit forever.
                self.invalidate();
                self.connection_state = ConnectionState::Failed;
                Err(PolyfillError::stream(
                    "Coinbase rejected the subscription",
                    StreamErrorKind::SubscriptionFailed,
                ))
            },
            Ok(message) => Ok(message),
            Err(error) => {
                self.transport.stats_mut().errors += 1;
                warn!("Invalid Coinbase frame: {error}");
                Err(self.lose_connection())
            },
        }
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

    // A silent socket never wakes poll_next. Arm a real deadline, reusing
    // the same timer and moving it only when the old deadline fires.
    fn timed_out(&mut self, cx: &mut Context<'_>) -> bool {
        let timeout = self.transport.reconnect_config().heartbeat_timeout;
        let Some(deadline) = self
            .transport
            .last_activity()
            .and_then(|last| last.checked_add(timeout))
        else {
            return false;
        };
        let deadline = Instant::from_std(deadline);
        if Instant::now() >= deadline {
            return true;
        }
        let timer = self
            .idle_timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
        if timer.as_mut().poll(cx).is_pending() {
            return false;
        }
        timer.as_mut().reset(deadline);
        timer.as_mut().poll(cx).is_ready()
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
                },
                ConnectionState::Connected => {},
            }

            if self.transport.is_connected() && self.timed_out(cx) {
                warn!("Coinbase heartbeat timed out");
                return Poll::Ready(Some(Err(self.lose_connection())));
            }
            let received = {
                let mut recv = std::pin::pin!(self.transport.recv());
                recv.as_mut().poll(cx)
            };
            let Poll::Ready(received) = received else {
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
    use futures::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as Frame;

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
        assert!(matches!(
            stream.handle_message(malformed.into_bytes(), later),
            Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            })
        ));
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books.is_empty());
    }

    #[tokio::test]
    async fn explicit_connect_denial_does_not_start_a_reconnect_on_poll() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
        let (_, result) = tokio::join!(
            crate::transport::tests::reject_upgrade(&listener, 401, 60),
            stream.subscribe_batch()
        );
        assert!(matches!(result, Err(PolyfillError::Auth { .. })));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn explicit_subscription_throttle_stops_polling_until_explicit_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
        let (_, result) = tokio::join!(
            crate::transport::tests::reject_upgrade(&listener, 429, 60),
            stream.subscribe_batch()
        );
        assert!(matches!(
            result,
            Err(PolyfillError::RateLimit {
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(60)
        ));
        assert!(stream.next().await.is_none());
    }

    async fn throttle_until_client_disconnects(listener: &TcpListener) {
        use tokio::io::AsyncWriteExt;

        let (mut socket, _) = listener.accept().await.unwrap();
        socket.readable().await.unwrap();
        let response = b"HTTP/1.1 429 Too Many Requests\r\n\
                         Retry-After: 60\r\nContent-Length: 0\r\n\r\n";
        socket.write_all(response).await.unwrap();
        // EOF means the client consumed the rejection and entered its retry sleep.
        let bytes = tokio::io::copy(&mut socket, &mut tokio::io::sink())
            .await
            .unwrap();
        assert!(bytes > 0);
    }

    #[tokio::test]
    async fn reconfiguration_preserves_automatic_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]).with_reconnect_config(
            ReconnectConfig {
                max_retries: 2,
                base_delay: Duration::ZERO,
                ..ReconnectConfig::default()
            },
        );
        assert!(matches!(
            stream.next().await,
            Some(Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            }))
        ));
        let server = throttle_until_client_disconnects(&listener);
        tokio::select! {
            result = stream.next() => panic!("retry finished early: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(3), server) => result.unwrap(),
        }
        stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 0,
            ..ReconnectConfig::default()
        });
        tokio::time::pause();
        tokio::select! {
            result = stream.next() => panic!("retry finished early: {result:?}"),
            _ = listener.accept() => panic!("retried before Retry-After"),
            _ = tokio::time::sleep(Duration::from_secs(59)) => {},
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
    async fn early_closes_yield_one_error_each_and_delay_the_second_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        // Longer than the test timeout, so waiting before the first retry would fail.
        let base_delay = Duration::from_secs(30);
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]).with_reconnect_config(
            ReconnectConfig {
                base_delay,
                ..ReconnectConfig::default()
            },
        );
        let server = async {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
                peer.next().await.unwrap().unwrap();
                peer.close(None).await.unwrap();
                assert_eq!(peer.next().await.unwrap().unwrap(), Frame::Close(None));
            }
        };
        let client = async {
            stream.subscribe_batch().await.unwrap();
            for reconnects in 0..2 {
                assert!(matches!(
                    stream.next().await,
                    Some(Err(PolyfillError::Stream {
                        kind: StreamErrorKind::ConnectionLost,
                        ..
                    }))
                ));
                assert_eq!(stream.get_stats().reconnect_count, reconnects);
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();

        tokio::time::pause();
        tokio::select! {
            result = stream.next() => panic!("retry finished early: {result:?}"),
            _ = listener.accept() => panic!("retried before base_delay"),
            _ = tokio::time::sleep(base_delay - Duration::from_secs(1)) => {},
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
    async fn exhausted_reconnect_returns_the_rate_limit_and_ends() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]).with_reconnect_config(
            ReconnectConfig {
                max_retries: 1,
                ..ReconnectConfig::default()
            },
        );
        stream
            .handle_message(SNAPSHOT.into(), DateTime::UNIX_EPOCH)
            .unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            }))
        ));
        assert!(stream.books.is_empty());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        let (_, result) = tokio::join!(
            crate::transport::tests::reject_upgrade(&listener, 429, 60),
            stream.next()
        );
        assert!(matches!(
            result,
            Some(Err(PolyfillError::RateLimit {
                retry_after: Some(delay),
                ..
            })) if delay == Duration::from_secs(60)
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn first_subscription_reuses_the_explicit_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            peer.next().await.unwrap().unwrap();
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        };
        let client = async {
            let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
            stream.connect().await.unwrap();
            stream.subscribe_batch().await.unwrap();
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Snapshot(_)))
            ));
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejected_product_ends_once_and_discards_both_books() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            peer.next().await.unwrap().unwrap();
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
            let denial = serde_json::json!({
                "type": "error", "message": "Invalid product ID", "reason": "untrusted rejection"
            });
            peer.send(Frame::Text(denial.to_string())).await.unwrap();
        };
        let client = async {
            stream.subscribe_batch().await.unwrap();
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Snapshot(_)))
            ));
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
            assert!(stream.books.is_empty());
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.next().await.is_none());
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    async fn stream_with_snapshot() -> (
        CoinbaseStream,
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
        let (connected, mut peer) = tokio::join!(stream.connect(), async {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(socket).await.unwrap()
        });
        connected.unwrap();
        peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        assert!(matches!(
            stream.next().await,
            Some(Ok(Message::Snapshot(_)))
        ));

        assert!(stream.has_snapshot(BTC));
        assert!(matches!(stream.spot(BTC), SpotState::Live(_)));
        (stream, peer)
    }

    #[tokio::test]
    async fn pending_close_invalidates_both_books_before_acknowledgement() {
        let (mut stream, _peer) = stream_with_snapshot().await;
        crate::transport::tests::backpressure_close(
            &mut stream.transport,
            crate::types::SocketClose {
                code: Some(1000),
                reason: String::new(),
            },
        )
        .await;
        assert!(futures::poll!(stream.next()).is_pending());
        assert!(stream.transport.is_closing());
        assert!(stream.books.is_empty());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));

        tokio::task::yield_now().await;
        assert!(matches!(
            stream.next().await,
            Some(Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            }))
        ));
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
        assert!(matches!(
            stream.next().await,
            Some(Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            }))
        ));
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books.is_empty());
    }

    #[tokio::test]
    async fn reconnect_applies_configuration_changed_after_gap_to_next_cycle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]).with_reconnect_config(
            ReconnectConfig {
                max_retries: 1,
                ..ReconnectConfig::default()
            },
        );
        assert!(matches!(
            stream.next().await,
            Some(Err(PolyfillError::Stream {
                kind: StreamErrorKind::ConnectionLost,
                ..
            }))
        ));

        let heartbeat_timeout = Duration::from_secs(5);
        stream = stream.with_reconnect_config(ReconnectConfig {
            max_retries: 0,
            heartbeat_timeout,
            ..ReconnectConfig::default()
        });
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            peer.next().await.unwrap().unwrap();
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
        };
        let client = async {
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Snapshot(_)))
            ));
            assert_eq!(
                stream.transport.reconnect_config().heartbeat_timeout,
                heartbeat_timeout
            );
            assert!(matches!(
                stream.next().await,
                Some(Err(PolyfillError::Stream {
                    kind: StreamErrorKind::ConnectionLost,
                    ..
                }))
            ));
            assert!(matches!(
                stream.next().await,
                Some(Err(PolyfillError::Stream {
                    kind: StreamErrorKind::ConnectionFailed,
                    ..
                }))
            ));
            assert!(stream.next().await.is_none());
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reconnect_replays_channels_and_waits_for_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = async {
            for reconnect in [false, true] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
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
            let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
            stream.subscribe_batch().await.unwrap();
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Snapshot(_)))
            ));
            let first = live(&stream).snapshot_id;
            assert!(matches!(
                stream.next().await,
                Some(Err(PolyfillError::Stream {
                    kind: StreamErrorKind::ConnectionLost,
                    ..
                }))
            ));
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.books.is_empty());
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Heartbeat(_)))
            ));
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.book(BTC).is_none());
            assert!(stream.books.is_empty());
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Snapshot(_)))
            ));
            assert_ne!(live(&stream).snapshot_id, first);
            assert_eq!(live(&stream).bid.size, Decimal::new(1, 8));
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }
}
