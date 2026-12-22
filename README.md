![polyfill-rs](header.png)

[![Crates.io](https://img.shields.io/crates/v/polyfill-rs.svg)](https://crates.io/crates/polyfill-rs)
[![Documentation](https://docs.rs/polyfill-rs/badge.svg)](https://docs.rs/polyfill-rs)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE)

A Rust client for the Polymarket CLOB with offline order signing, typed submission outcomes and fixed-point order books.

## Quick Start

Add to your `Cargo.toml`:

```toml
[dependencies]
polyfill-rs = "0.3.0"
```

```rust
use polyfill_rs::ClobClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = ClobClient::new("https://clob.polymarket.com");
    let markets = client.get_sampling_markets(None).await?;
    println!("Found {} markets", markets.data.len());
    Ok(())
}
```

## Why polyfill-rs?

**Order safety**: signing does no network I/O, and submitting tells you whether the order was accepted, refused or might be live

**Fixed-point order books**: integer prices and sizes inside, exact decimals at the API

**Typed market rules**: tick size, minimum size and exchange route come from one market lookup and are checked before signing

## Benchmarks

```bash
# Offline: order signing, JSON parsing and order book updates
cargo bench --bench comparison_benchmarks

# Online: REST latency from your machine (the example requires .env with API credentials)
cargo bench --bench network_benchmarks
cargo run --example performance_benchmark --release
```

REST latency depends mostly on your network. Create one client and reuse it, because it keeps its connections open between requests.

## Upgrading from 0.2

The order API changed, so code written for 0.2 or for `polymarket-rs-client` needs edits:

| Before | Now |
|--------|-----|
| `with_l1_headers(host, key, chain_id)` then `set_funder(address, type)` | `with_l1_headers(host, key, wallet)?`; only Polygon is supported |
| `create_or_derive_api_key(nonce)` | `set_credential_nonce(nonce)`, then `create_or_derive_api_key()` |
| `OrderOptions` with optional fields | `OrderRules`, all fields required; see `ClobMarketDetails::order_rules` |
| `create_order(&args, expiration, options).await` | `create_order(&args, &rules, now_ms)` |
| `create_market_order(&args, options).await` | `create_market_order(&args, book, &rules, now_ms)` with a fresh `get_order_book` result |
| `post_order`, `post_order_with_options`, `create_and_post_order` | `submit(&order, time_in_force)`, returning a `Submission` |
| `post_orders(&[PostOrderArgs])` | `post_orders(&[(&order, time_in_force)])` |
| `SignedOrderWithHash { order, expected_order_id }` | `SignedOrder` with `id()` |
| `cancel(id)`, `cancel_orders`, `cancel_all`, `cancel_market_orders` | `cancel(CancelScope)`, returning a `CancelResponse`; check `outcome(id)` |
| `get_balance_allowance(params)` | `get_balance_allowance(BalanceAsset)` |
| `start_keepalive`, `prewarm_connections`, `prewarm_order_submission` | Removed; reuse one client |

## Usage Examples

**Place and cancel an order:**
```rust
use polyfill_rs::{
    time::now_millis, CancelOutcome, CancelScope, ClobClient, OrderArgs, Side, Submission,
    TimeInForce, Wallet,
};
use rust_decimal_macros::dec;

let wallet = Wallet::Deposit(deposit_address);
let client = ClobClient::with_l2_headers(host, private_key, wallet, api_creds)?;

// Fetch the market's exchange route, tick and minimum size once; reuse them for every order.
let market = client.get_clob_market_info(condition_id).await?;
let rules = market.order_rules(condition_id, token_id)?;

// Signing is local. The order ID is known before anything is sent.
let args = OrderArgs::new(token_id, dec!(0.75), dec!(100), Side::BUY);
let order = client.create_order(&args, &rules, now_millis())?;

// An error here means nothing was sent.
match client.submit(&order, TimeInForce::Gtc { post_only: true }).await? {
    Submission::Accepted(status) => println!("{} is {status:?}", order.id()),
    Submission::Rejected(reason) => return Err(reason.into()),
    // The order may be live. Look it up or cancel it before signing a replacement.
    Submission::Unknown(error) => eprintln!("Reconcile {}: {error}", order.id()),
}

// HTTP success alone does not confirm a cancellation. Check this order's outcome.
let reply = client.cancel(CancelScope::Order(order.id())).await?;
match reply.outcome(order.id()) {
    CancelOutcome::Canceled => {}
    CancelOutcome::Refused(reason) => return Err(reason.into()),
    CancelOutcome::Unconfirmed => return Err("cancellation reply omits the order".into()),
}
```

Polymarket applies fees at match time. Signed orders do not include fee information; query
`client.get_clob_market_info(condition_id).await?.fee_details` when you need fee parameters for
estimation or simulation. A missing schedule is unknown, not zero. Pass shares, not USD, to
`calculate_fee(shares, price, &schedule, FeeRole::Taker)?`.

API-only users must wrap USDC.e into pUSD through Polymarket's Collateral Onramp before trading.
This crate exposes the V2 contract addresses only; it does not include an onchain provider or wrap
helper.

**High-Frequency Market Making:**
```rust
use polyfill_rs::{OrderBookImpl, Side};

// Build a local book from an initial snapshot before processing live updates.
let snapshot = client.get_order_book(token_id).await?;
let mut book = OrderBookImpl::new(token_id.to_owned(), 100);
for bid in snapshot.bids {
    book.apply_level(Side::BUY, bid.price, bid.size)?;
}
for ask in snapshot.asks {
    book.apply_level(Side::SELL, ask.price, ask.size)?;
}
let spread = book.spread_fast(); // Returns in ticks
```

## How It Works

The library has four main pieces that work together:

### Order Book Engine
Critical path optimization through fixed-point arithmetic and memory layout design:

- **Before**: `BTreeMap<Decimal, Decimal>` (heap allocations, decimal arithmetic overhead)
- **After**: `BTreeMap<u32, i64>` (stack-allocated keys, branchless integer operations)

Order book updates achieve ~10x throughput improvement by eliminating decimal parsing in the critical path. Price quantization happens at ingress boundaries, maintaining IEEE 754 compatibility at API surfaces while using fixed-point internally for cache efficiency.

*Want to see how this works?* Check out `src/book.rs` - every optimization has the commented-out "before" code so you can see exactly what changed and why.

### Market Impact Engine
Estimates what an order would cost against the visible book:

```rust
let impact = book.calculate_market_impact(Side::BUY, Decimal::from(1000));
// Returns: VWAP, total cost, basis point impact, liquidity consumption
```

It walks the book's own levels and returns `None` if they cannot fill the requested size.

### Market Data Infrastructure
Public CLOB streams expose market events and peer close details. Your application controls retries and rebuilds its book from fresh snapshots after a disconnect.

### Protocol Layer
EIP-712 order signing and HMAC-SHA256 request authentication. The client never follows redirects and never retries a request by itself. `retry::with_retry` can repeat reads with backoff and refuses to repeat writes.

## HTTP Client Configurations

```rust
// For co-located servers (aggressive settings)
let client = ClobClient::new_colocated("https://clob.polymarket.com");

// For internet connections (conservative, reliable)
let client = ClobClient::new_internet("https://clob.polymarket.com");

// Standard balanced configuration
let client = ClobClient::new("https://clob.polymarket.com");
```

**Configuration details:**
- **Colocated**: 20 idle connections per host, 1s connect and 10s total timeout, no compression
- **Internet**: 5 idle connections per host, 10s connect and 60s total timeout, gzip
- **Standard**: 10 idle connections per host, 10s connect and 30s total timeout, gzip

## Basic Usage

### Wallets and Credentials

```rust
use polyfill_rs::{ClobClient, Wallet};

// Select Eoa only when the signing key holds the funds itself.
let mut client = ClobClient::with_l1_headers(
    "https://clob.polymarket.com",
    &std::env::var("PRIVATE_KEY")?,
    Wallet::Eoa,
)?;

// Nonce defaults to zero. Call set_credential_nonce before changing credential sets.
let api_creds = client.create_or_derive_api_key().await?;
client.set_api_creds(api_creds);
```

### Order Rules

`ClobMarketDetails::order_rules` resolves the exchange route, tick size and minimum shares of a
market. If you already have them, for example from Gamma, build `OrderRules` yourself and get the
route from `Route::from_version(version, neg_risk)`. Use a `clobTokenIds` entry for `v1` (CTF) or
a `positionIds` entry for `v2`. Missing or unsupported versions must not fall back to CTF.

Limit orders use shares and rest on the book: submit them with `TimeInForce::Gtc` or
`TimeInForce::Gtd`. An immediate BUY spends USD instead:

```rust
use polyfill_rs::{MarketOrderArgs, TimeInForce};
use rust_decimal_macros::dec;

let args = MarketOrderArgs {
    token_id: token_id.to_owned(),
    amount: dec!(25),                 // USD, in whole cents
    max_price: dec!(0.52),            // cap on signed USD per share after rounding
    minimum_market_buy_cash: dec!(1), // smallest spend this market accepts
};
let book = client.get_order_book(token_id).await?;
let order = client.create_market_order(&args, book, &rules, now_millis())?;
let submission = client.submit(&order, TimeInForce::Fok).await?;
```

### Real-Time Order Book Tracking

Here's where it gets interesting. You can track live order books for multiple tokens:

```rust
use polyfill_rs::{Exchange, OrderBookManager, OrderDelta, Side};
use rust_decimal_macros::dec;

let book_manager = OrderBookManager::new(50); // Keep top 50 price levels
let exchange = Exchange::Polymarket;
book_manager.get_or_create_book(exchange, "market_token").await;

// This is what happens when you get a WebSocket update
let delta = OrderDelta {
    token_id: "market_token".to_string(),
    timestamp: chrono::Utc::now(),
    side: Side::BUY,
    price: dec!(0.75),
    size: dec!(100), // 0 means remove this price level
    sequence: 1,
};

book_manager.apply_delta(exchange, delta).await?;

// Get a local copy for analytics
let book = book_manager.get_or_create_book(exchange, "market_token").await;
let spread = book.spread();           // How tight is the market?
let mid_price = book.mid_price();     // Fair value estimate
let best_bid = book.best_bid();       // Highest buy price
let best_ask = book.best_ask();       // Lowest sell price
```

The `apply_delta` operation now executes in constant time with predictable cache behavior.

### Market Impact Analysis

Before you place a big order, you probably want to know what it'll cost you:

```rust
use polyfill_rs::{types::MarketOrderRequest, FillEngine, Side};
use rust_decimal_macros::dec;

let mut fill_engine = FillEngine::new(
    dec!(0.001), // minimum fill size
    dec!(0.02),  // max slippage: 2%
    10,          // simulation fee in basis points
);

// Simulate buying $1000 worth
let order = MarketOrderRequest {
    token_id: "market_token".to_string(),
    side: Side::BUY,
    amount: dec!(1000),
    slippage_tolerance: Some(dec!(0.005)), // 0.5%
    client_id: None,
};

let result = fill_engine.execute_market_order(&order, &book)?;

println!("If you bought $1000 worth right now:");
println!("- Average price: ${}", result.average_price);
println!("- Total tokens: {}", result.total_size);
println!("- Fees: ${}", result.fees);
if let Some(impact) = book.calculate_market_impact(order.side, result.total_size) {
    println!("- Market impact: {}%", impact.impact_pct);
}
```

This tells you exactly what would happen without actually placing the order. Super useful for position sizing.

### WebSocket Streaming (The Fun Part)

`WsTransport` owns one socket: it answers control pings, acknowledges a peer close and never
exposes handshake response text. You send the subscription, the text `PING` that Polymarket
expects every ten seconds, and decode the frames. Public order books need no credentials.

```rust
use polyfill_rs::{BookMessage, CloseDisposition, RawMessage, WsTransport};
use std::time::Duration;

let mut socket = WsTransport::new("wss://ws-subscriptions-clob.polymarket.com/ws/market");
let subscription = serde_json::json!({
    "type": "market",
    "assets_ids": ["token_id_1", "token_id_2"],
    "initial_dump": true,
    "custom_feature_enabled": true,
});
socket.connect().await?;
'connect: loop {
    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    let mut open = socket.send(&subscription).await.is_ok();
    while open {
        let message = tokio::select! {
            _ = heartbeat.tick() => {
                // PONG counts as activity, so a stale socket is a dead one.
                open = !socket.is_stale(Duration::from_secs(30))
                    && socket.send_text("PING".into()).await.is_ok();
                continue;
            }
            message = socket.recv() => message,
        };
        match message {
            Some(Ok(RawMessage::Text(text))) if text == "PONG" => {}
            Some(Ok(RawMessage::Text(text))) => {
                // A frame holds one event or an array of events.
                let events: Vec<BookMessage> = if text.starts_with('[') {
                    serde_json::from_str(&text)?
                } else {
                    vec![serde_json::from_str(&text)?]
                };
                for event in events {
                    println!("{:?}: {:?}", event.event_type, event.asset_id);
                }
            }
            Some(Ok(RawMessage::Binary(_))) => {}
            Some(Ok(RawMessage::Close(close))) => match close.disposition() {
                CloseDisposition::Retry => break,
                CloseDisposition::Resolved => break 'connect,
                CloseDisposition::Review => {
                    eprintln!("Review close {:?}: {}", close.code, close.reason);
                    break 'connect;
                }
            },
            Some(Err(_)) | None => break,
        }
    }
    socket.reconnect().await?;
}
```

Use a separate connection for the authenticated USER channel, and send its subscription with
`WsTransport::send_private`. It refuses to write while tungstenite's TRACE logging would print
the credentials.

### Example: Simple Spread Trading Bot

Here's a basic bot that looks for wide spreads and tries to capture them:

```rust
use polyfill_rs::{ClobClient, Exchange, OrderBookManager, Result, Side};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

struct SpreadBot {
    client: ClobClient,
    book_manager: OrderBookManager,
    min_spread_pct: Decimal,  // Only trade if spread > this %
    position_size: Decimal,   // How much to trade each time
}

impl SpreadBot {
    async fn check_opportunity(&mut self, token_id: &str) -> Result<bool> {
        let book = self.book_manager.get_or_create_book(Exchange::Polymarket, token_id).await;
        
        // Get current market state
        let spread_pct = book.spread_pct().unwrap_or_default();
        let best_bid = book.best_bid();
        let best_ask = book.best_ask();
        
        // Only trade if spread is wide enough and we have liquidity
        if spread_pct > self.min_spread_pct && best_bid.is_some() && best_ask.is_some() {
            println!("Found opportunity: {}% spread on {}", spread_pct, token_id);
            
            // Check if our order size would move the market too much
            let impact = book.calculate_market_impact(Side::BUY, self.position_size);
            if let Some(impact) = impact {
                if impact.impact_pct < dec!(0.01) { // < 1% impact
                    return Ok(true);
                }
            }
        }
        
        Ok(false)
    }
    
    async fn execute_trade(&mut self, token_id: &str) -> Result<()> {
        // This is where you'd actually place orders
        // Left as an exercise for the reader :)
        println!("Would place orders for {}", token_id);
        Ok(())
    }
}
```

The key insight: with fast order book updates, you can check hundreds of tokens for opportunities without the library being the bottleneck.

**Pro tip**: The trading strategy examples in the code include detailed comments about market microstructure, order flow, and risk management techniques.

## Configuration Tips

### Order Book Depth Settings

`max_depth` sets how many levels per side reads return:

```rust
// For most trading bots: 10-50 levels is plenty
let book_manager = OrderBookManager::new(20);

// For market making: maybe 100+ levels
let book_manager = OrderBookManager::new(100);

// For analysis/research: go higher
let book_manager = OrderBookManager::new(500);
```

The book keeps deeper levels, so they reappear when better ones are removed. A larger depth makes reads such as `snapshot` copy more levels.

*The code comments in `src/book.rs` explain the memory layout and why we chose these specific data structures for different use cases.*

### WebSocket Reconnection

`WsTransport::reconnect` retries up to `ReconnectConfig::max_retries` times and keeps its
backoff between calls, so a server that accepts and then closes is not retried in a tight loop.
The first retry is immediate; the delay resets after a connection outlives `heartbeat_timeout`.
Discard old book state before processing snapshots from a new connection.
`SocketClose::disposition` maps a peer close to retry, resolved or review.

`CoinbaseStream` reconnects and resubscribes by itself. Each loss yields one `ConnectionLost`
error and clears its books: record the gap and keep polling. Any other error is final, and the
next poll returns `None`.

### Memory Usage

If you're tracking lots of tokens, you might want to clean up stale books:

```rust
// Remove books that haven't updated in 5 minutes
let removed = book_manager.cleanup_stale_books(Duration::from_secs(300)).await;
println!("Cleaned up {} stale order books", removed);
```

### Market Microstructure Compliance
Automatic tick size validation and price quantization prevent market fragmentation and ensure exchange compatibility. Sub-tick pricing rejection happens at ingress with zero-cost integer modulo operations.

*Tick alignment implementation includes detailed analysis of market maker adverse selection and the role of minimum price increments in maintaining orderly markets.*

### Memory Management
A book's memory grows with the number of active price levels, whatever its `max_depth`. Remove idle books with `cleanup_stale_books`.
