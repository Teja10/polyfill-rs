//! Coinbase WebSocket stream for level2 orderbook data
//!
//! High-performance WebSocket implementation for Coinbase Exchange orderbook
//! with automatic reconnection and local orderbook state management.

use crate::book::OrderBook;
use crate::coinbase::decode::{
    add_exact_size, add_units, exact_level, parse_message, parse_side, project_level,
    quantity_units,
};
use crate::coinbase::types::{
    Message, SpotObservation, SpotSource, SpotState, Subscribe, Unsubscribe,
};
use crate::errors::{PolyfillError, Result, StreamErrorKind};
use crate::stream::{ConnectionState, ReconnectConfig, StreamStats};
use crate::transport::{RawMessage, WsTransport};
use crate::types::{BookLevel, Price, Qty, Side};
use chrono::{DateTime, Utc};
use futures::Stream;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::time::{Instant, Sleep};
use tracing::{error, info, warn};

#[derive(Default)]
struct SpotSide {
    exact: BTreeMap<Decimal, Decimal>,
    // Partition positive tick totals so a deletion promotes just one level.
    visible: BTreeMap<Price, Qty>,
    reserve: BTreeMap<Price, Qty>,
}

impl SpotSide {
    fn load_snapshot(
        &mut self,
        book: &mut OrderBook,
        side: Side,
        depth: usize,
        levels: &[(String, String)],
    ) -> Result<()> {
        // Sum duplicate prices before rounding; updates instead replace the entire price.
        for (price, size) in levels {
            let (price, size) = exact_level(price, size)?;
            if !size.is_zero() {
                let total = self.exact.entry(price).or_default();
                *total = add_exact_size(*total, size)?;
            }
        }
        for (&price, &size) in &self.exact {
            if let Some((tick, units)) = project_level(price, size)? {
                if units > 0 {
                    let total = self.reserve.entry(tick).or_default();
                    *total = add_units(*total, units)?;
                }
            }
        }
        self.fill(book, side, depth);
        Ok(())
    }

    fn apply(
        &mut self,
        book: &mut OrderBook,
        side: Side,
        depth: usize,
        (price, size): (Decimal, Decimal),
    ) -> Result<()> {
        let previous = if size.is_zero() {
            self.exact.remove(&price)
        } else {
            self.exact.insert(price, size)
        };
        let Some((tick, units)) = project_level(price, size)? else {
            return Ok(());
        };
        let old = previous
            .map(quantity_units)
            .transpose()?
            .unwrap_or_default();
        if old == units {
            return Ok(());
        }

        if let Some(total) = self.visible.get_mut(&tick) {
            *total = add_units(*total - old, units)?;
            book.apply_level_fast(side, tick, *total);
            if *total == 0 {
                self.visible.remove(&tick);
                self.fill(book, side, depth);
            }
            return Ok(());
        }

        if let Some(total) = self.reserve.get_mut(&tick) {
            *total = add_units(*total - old, units)?;
            if *total == 0 {
                self.reserve.remove(&tick);
            }
            return Ok(());
        }

        // A new tick can displace only the worst visible price.
        if self.visible.len() == depth {
            let displaced = match side {
                Side::BUY => self
                    .visible
                    .first_entry()
                    .filter(|entry| *entry.key() < tick),
                Side::SELL => self
                    .visible
                    .last_entry()
                    .filter(|entry| *entry.key() > tick),
            };
            let Some(entry) = displaced else {
                self.reserve.insert(tick, units);
                return Ok(());
            };
            let (price, qty) = entry.remove_entry();
            self.reserve.insert(price, qty);
            book.apply_level_fast(side, price, 0);
        }
        self.visible.insert(tick, units);
        book.apply_level_fast(side, tick, units);
        Ok(())
    }

    fn fill(&mut self, book: &mut OrderBook, side: Side, depth: usize) {
        while self.visible.len() < depth {
            let best = match side {
                Side::BUY => self.reserve.pop_last(),
                Side::SELL => self.reserve.pop_first(),
            };
            let Some((tick, units)) = best else {
                break;
            };
            self.visible.insert(tick, units);
            book.apply_level_fast(side, tick, units);
        }
    }
}

/// Keep all exact levels: deleting the best can promote a level outside
/// the legacy book's depth or below its minimum representable quantity.
struct SpotBook {
    bids: SpotSide,
    asks: SpotSide,
    exchange_time: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
    snapshot_id: u64,
}

impl SpotBook {
    fn side_mut(&mut self, side: Side) -> &mut SpotSide {
        match side {
            Side::BUY => &mut self.bids,
            Side::SELL => &mut self.asks,
        }
    }

    fn quote<'a>(&self, product_id: &'a str) -> Option<SpotObservation<'a>> {
        let (&bid, &bid_size) = self.bids.exact.last_key_value()?;
        let (&ask, &ask_size) = self.asks.exact.first_key_value()?;
        (bid < ask).then_some(SpotObservation {
            source: SpotSource::Coinbase,
            product_id,
            bid: BookLevel {
                price: bid,
                size: bid_size,
            },
            ask: BookLevel {
                price: ask,
                size: ask_size,
            },
            exchange_time: self.exchange_time,
            observed_at: self.observed_at,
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
    subscription_started: bool,
    books: HashMap<String, OrderBook>,
    spot_books: HashMap<String, SpotBook>,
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
            subscription_started: false,
            books: HashMap::new(),
            spot_books: HashMap::new(),
            snapshot_id: 0,
            max_depth: 100,
            connection_state: ConnectionState::Connected,
            idle_timer: None,
        }
    }

    /// Set the maximum orderbook depth to maintain
    pub fn with_max_depth(mut self, depth: usize) -> Self {
        if depth == self.max_depth {
            return self;
        }
        for (id, book) in &mut self.books {
            book.reset_projection(depth);
            let spot = self
                .spot_books
                .get_mut(id)
                .expect("each projected book has an exact book for the same product");
            for side in [Side::BUY, Side::SELL] {
                let levels = spot.side_mut(side);
                levels.reserve.append(&mut levels.visible);
                levels.fill(book, side, depth);
            }
        }
        self.max_depth = depth;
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

    fn clear_books(&mut self) {
        self.books.clear();
        self.spot_books.clear();
    }

    fn invalidate(&mut self) {
        self.transport.disconnect();
        self.subscription_started = false;
        self.clear_books();
        self.idle_timer = None;
    }

    /// Subscribe to level2 orderbook updates (requires authentication)
    ///
    /// Must be called within 5 seconds of connecting or the connection will be dropped.
    /// Note: level2 now requires authentication on Coinbase Exchange.
    /// Use `subscribe_batch()` for unauthenticated access. If the server rejects
    /// the subscription, the stream yields `SubscriptionFailed` once and ends.
    pub async fn subscribe(&mut self) -> Result<()> {
        self.subscribe_to(Subscribe::level2).await
    }

    /// Subscribe to level2_batch orderbook updates (no authentication required)
    ///
    /// Delivers updates in 50ms batches. This is the recommended method for
    /// unauthenticated access to orderbook data. If the server rejects the
    /// subscription, the stream yields `SubscriptionFailed` once and ends.
    pub async fn subscribe_batch(&mut self) -> Result<()> {
        self.subscribe_to(Subscribe::level2_batch).await
    }

    async fn subscribe_to(&mut self, request: fn(Vec<String>) -> Subscribe) -> Result<()> {
        let next = request(std::mem::take(&mut self.subscription.product_ids));
        let replacing = self.subscription_started && self.subscription.channels != next.channels;
        self.subscription = next;
        if replacing || !self.transport.is_connected() {
            self.connect().await?;
        }
        // A canceled flush may leave the request buffered on this socket.
        self.subscription_started = true;
        self.transport
            .send(&self.subscription)
            .await
            .inspect_err(|_| self.invalidate())
    }

    /// Stop all subscribed channels and discard buffered frames and books.
    /// Returns a transport error if the unsubscribe could not be sent. Canceling
    /// an in-flight unsubscribe also disconnects and stops automatic retries.
    pub async fn unsubscribe(&mut self) -> Result<()> {
        // A buffered unsubscribe may reach the server even if the flush is canceled.
        struct StopOnDrop<'a>(&'a mut CoinbaseStream);

        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.invalidate();
                self.0.connection_state = ConnectionState::Failed;
            }
        }

        let unsubscribe = Unsubscribe {
            type_: "unsubscribe",
            product_ids: self.subscription.product_ids.clone(),
            channels: self.subscription.channels.clone(),
        };
        let guard = StopOnDrop(self);
        guard.0.transport.send(&unsubscribe).await
    }

    /// Returns the exact quote for `product_id`, or a gap until a valid
    /// two-sided book exists on the current connection.
    pub fn spot(&self, product_id: &str) -> SpotState<'_> {
        self.spot_books
            .get_key_value(product_id)
            .and_then(|(id, book)| book.quote(id))
            .map_or(SpotState::Gap, SpotState::Live)
    }

    /// Returns the fixed-point book for `product_id` after its snapshot.
    pub fn book(&self, product_id: &str) -> Option<&OrderBook> {
        self.books.get(product_id)
    }

    /// Get all orderbooks
    pub fn books(&self) -> &HashMap<String, OrderBook> {
        &self.books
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
                let mut spot = SpotBook {
                    bids: SpotSide::default(),
                    asks: SpotSide::default(),
                    observed_at,
                    exchange_time: None,
                    snapshot_id: self.snapshot_id,
                };
                let mut book = OrderBook::new(id.clone(), self.max_depth);
                for (side, levels) in [(Side::BUY, &snapshot.bids), (Side::SELL, &snapshot.asks)] {
                    spot.side_mut(side)
                        .load_snapshot(&mut book, side, self.max_depth, levels)?;
                }
                book.timestamp = observed_at;
                self.books.insert(id.clone(), book);
                self.spot_books.insert(id.clone(), spot);
            },
            Message::L2Update(update) => {
                let id = &update.product_id;
                let (Some(book), Some(spot)) =
                    (self.books.get_mut(id), self.spot_books.get_mut(id))
                else {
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
                    let side = parse_side(side)?;
                    spot.side_mut(side).apply(
                        book,
                        side,
                        self.max_depth,
                        exact_level(price, size)?,
                    )?;
                }
                spot.exchange_time = Some(time);
                spot.observed_at = observed_at;
                book.timestamp = observed_at;
            },
            Message::Heartbeat(_)
            | Message::Subscriptions(_)
            | Message::Match(_)
            | Message::Error(_) => {},
        }
        Ok(Some(message))
    }

    /// Discard all books and replay the selected channels on a new socket.
    /// Returns connection or subscription errors without restoring old books.
    /// After failure or cancellation, polling ends until the caller explicitly
    /// connects again.
    pub async fn reconnect(&mut self) -> Result<()> {
        // The handshake can finish before the subscription flush is canceled.
        struct ReconnectGuard<'a>(&'a mut CoinbaseStream);

        impl Drop for ReconnectGuard<'_> {
            fn drop(&mut self) {
                if matches!(self.0.connection_state, ConnectionState::Failed) {
                    self.0.transport.disconnect();
                }
            }
        }

        self.invalidate();
        self.connection_state = ConnectionState::Failed;
        let guard = ReconnectGuard(self);
        guard.0.transport.reconnect().await?;
        guard.0.transport.send(&guard.0.subscription).await?;
        guard.0.subscription_started = true;
        guard.0.connection_state = ConnectionState::Connected;
        Ok(())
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
                    self.subscription_started = true;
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
                    self.clear_books();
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
    fn bounded_projection_restores_updated_reserves_on_both_sides() {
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
        assert!(stream.book(BTC).unwrap().best_bid().is_none());
        assert_eq!(live(&stream).bid.price, Decimal::ONE);
        stream = stream.with_max_depth(1);
        assert_eq!(
            stream.book(BTC).unwrap().best_bid().unwrap().price,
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
    fn duplicate_snapshot_prices_sum_before_rounding_and_updates_replace() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let snapshot = r#"{"type":"snapshot","product_id":"BTC-USD",
            "bids":[["0.1","1"],["0.10000","2"],["0.1","0"]],
            "asks":[["1","0.00004"],["1.00","0.00004"]]}"#;
        stream
            .handle_message(snapshot.into(), DateTime::UNIX_EPOCH)
            .unwrap();
        let book = stream.book(BTC).unwrap();
        assert_eq!(live(&stream).bid.size, Decimal::from(3));
        assert_eq!(book.best_bid().unwrap().size, Decimal::from(3));
        assert_eq!(live(&stream).ask.size, Decimal::new(8, 5));
        assert_eq!(book.best_ask().unwrap().size, Decimal::new(1, 4));

        change(&mut stream, r#"["buy","0.10","4"],["sell","1","0"]"#);
        let book = stream.book(BTC).unwrap();
        assert_eq!(book.best_bid().unwrap().size, Decimal::from(4));
        assert!(book.best_ask().is_none());
    }

    #[test]
    fn duplicate_snapshot_precision_loss_invalidates_both_books() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let now = DateTime::UNIX_EPOCH;
        stream.handle_message(SNAPSHOT.into(), now).unwrap();
        let snapshot = r#"{"type":"snapshot","product_id":"BTC-USD",
            "bids":[["0.1","10.00005"],["0.10000","0.0000000000000000000000000001"]],
            "asks":[["1","1"]]}"#;
        assert!(stream.handle_message(snapshot.into(), now).is_err());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books().is_empty());
    }

    #[test]
    fn duplicate_snapshot_quantity_overflow_invalidates_both_books() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let now = DateTime::UNIX_EPOCH;
        stream.handle_message(SNAPSHOT.into(), now).unwrap();
        let snapshot = r#"{"type":"snapshot","product_id":"BTC-USD",
            "bids":[["0.1","461168601842738"],["0.10000","461168601842738"]],
            "asks":[["1","1"]]}"#;
        assert!(stream.handle_message(snapshot.into(), now).is_err());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books().is_empty());
    }

    #[test]
    fn corrupt_batch_invalidates_both_books() {
        let mut stream = CoinbaseStream::new(vec![BTC.into()]);
        let now = DateTime::UNIX_EPOCH;
        stream.handle_message(SNAPSHOT.into(), now).unwrap();
        let bad = UPDATE.replace("0.00000002", "-1");
        assert!(stream.handle_message(bad.into_bytes(), now).is_err());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.books().is_empty());
        assert!(stream.handle_message(UPDATE.into(), now).unwrap().is_none());
        assert!(!stream.has_snapshot(BTC));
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
        assert!(stream.books().is_empty());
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
    async fn canceling_explicit_reconnect_during_retry_after_stops_polling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]).with_reconnect_config(
            ReconnectConfig {
                max_retries: 2,
                base_delay: Duration::ZERO,
                ..ReconnectConfig::default()
            },
        );
        let server = throttle_until_client_disconnects(&listener);
        tokio::select! {
            result = stream.reconnect() => panic!("reconnect finished early: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(3), server) => result.unwrap(),
        }
        assert!(!stream.is_connected());
        assert!(stream.next().await.is_none());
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
    async fn exhausted_explicit_reconnect_does_not_grant_another_retry_budget() {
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
        let (_, result) = tokio::join!(
            crate::transport::tests::reject_upgrade(&listener, 429, 60),
            stream.reconnect()
        );
        assert!(matches!(
            result,
            Err(PolyfillError::RateLimit {
                retry_after: Some(delay),
                ..
            }) if delay == Duration::from_secs(60)
        ));
        assert!(stream.books().is_empty());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn rejected_level2_ends_once_and_discards_both_books() {
        assert_terminal_rejection("level2", "Authentication required").await;
    }

    #[tokio::test]
    async fn rejected_batch_product_ends_once_and_discards_both_books() {
        assert_terminal_rejection("level2_batch", "Invalid product ID").await;
    }

    #[tokio::test]
    async fn first_subscription_reuses_explicit_socket_but_channel_change_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = async {
            for channel in ["level2", "level2_batch"] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
                let text = peer.next().await.unwrap().unwrap().into_text().unwrap();
                let request: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(request["channels"][0], channel);
                peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
            }
        };
        let client = async {
            let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
            stream.connect().await.unwrap();
            stream.subscribe().await.unwrap();
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Snapshot(_)))
            ));
            stream.subscribe_batch().await.unwrap();
            assert!(!stream.has_snapshot(BTC));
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

    async fn assert_terminal_rejection(channel: &str, message: &str) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut stream = CoinbaseStream::with_url(&url, vec![BTC.into()]);
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            let text = peer.next().await.unwrap().unwrap().into_text().unwrap();
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(request["channels"][0], channel);
            peer.send(Frame::Text(SNAPSHOT.into())).await.unwrap();
            let denial = serde_json::json!({
                "type": "error", "message": message, "reason": "untrusted rejection"
            });
            peer.send(Frame::Text(denial.to_string())).await.unwrap();
        };
        let client = async {
            if channel == "level2" {
                stream.subscribe().await.unwrap();
            } else {
                stream.subscribe_batch().await.unwrap();
            }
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
            assert!(stream.books().is_empty());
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
    async fn canceling_unsubscribe_disconnects_and_stops_both_books() {
        let (mut stream, _peer) = stream_with_snapshot().await;
        {
            let unsubscribe = std::pin::pin!(stream.unsubscribe());
            crate::transport::tests::exhaust_budget().await;
            assert!(futures::poll!(unsubscribe).is_pending());
        }
        assert!(!stream.is_connected());
        assert!(stream.books().is_empty());
        assert!(matches!(stream.spot(BTC), SpotState::Gap));
        assert!(stream.next().await.is_none());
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
        assert!(stream.books().is_empty());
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
        assert!(stream.books().is_empty());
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
    async fn public_reconnect_replays_channels_and_waits_for_snapshot() {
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
            assert!(stream.books().is_empty());
            assert!(matches!(
                stream.next().await,
                Some(Ok(Message::Heartbeat(_)))
            ));
            assert!(matches!(stream.spot(BTC), SpotState::Gap));
            assert!(stream.book(BTC).is_none());
            assert!(stream.books().is_empty());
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
