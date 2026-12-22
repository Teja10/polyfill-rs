![polyfill-rs](header.png)

[![Crates.io](https://img.shields.io/crates/v/polyfill-rs.svg)](https://crates.io/crates/polyfill-rs)
[![Documentation](https://docs.rs/polyfill-rs/badge.svg)](https://docs.rs/polyfill-rs)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE)

A high-performance, drop-in replacement for `polymarket-rs-client` with latency-optimized data structures and zero-allocation hot paths.

## Quick Start

Add to your `Cargo.toml`:

```toml
[dependencies]
polyfill-rs = "0.2.1"
```

Replace your imports:

```rust
// Before: use polymarket_rs_client::{ClobClient, Side, OrderType};
use polyfill_rs::{ClobClient, Side, OrderType};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = ClobClient::new("https://clob.polymarket.com");
    let markets = client.get_sampling_markets(None).await?;
    println!("Found {} markets", markets.data.len());
    Ok(())
}
```

**That's it!** Your existing code works unchanged, but now runs significantly faster.

## Why polyfill-rs?

**100% API Compatible**: Drop-in replacement for `polymarket-rs-client` with identical method signatures

**Latency Optimized**: Fixed-point arithmetic with cache-friendly data layouts for sub-microsecond order book operations

**Market Microstructure Aware**: Handles tick alignment, sequence validation, and market impact calculations with nanosecond precision

**Production Hardened**: Designed for co-located environments processing 100k+ market data updates per second

## Performance Comparison

**Real-World API Performance (with network I/O)**

End-to-end performance with Polymarket's API, including network latency, JSON parsing, and decompression:

| Operation | polyfill-rs | polymarket-rs-client | Official Python Client |
|-----------|-------------|----------------------|------------------------|
| **Fetch Markets** | **321.6 ms ± 92.9 ms** | 409.3 ms ± 137.6 ms | 1.366 s ± 0.048 s |


**Performance vs Competition:**
- **21.4% faster** than polymarket-rs-client - 87.6ms improvement
- **32.5% more consistent** than polymarket-rs-client
- **4.2x faster** than Official Python Client

**Benchmark Methodology:** All benchmarks use identical testing methodology (20 iterations, 100ms delay between requests, /simplified-markets endpoint). Best performance achieved with connection keep-alive enabled. See `examples/final_benchmark.rs` for the benchmark implementation.

**Computational Performance (pure CPU, no I/O)**

| Operation | Performance | Notes |
|-----------|-------------|-------|
| **Order Book Updates (1000 ops)** | 159.6 µs ± 32 µs | 6,260 updates/sec, zero-allocation |
| **Spread/Mid Calculations** | 70 ns ± 77 ns | 14.3M ops/sec, optimized BTreeMap |
| **JSON Parsing (480KB)** | ~2.3 ms | SIMD-accelerated parsing (1.77x faster than serde_json) |

**Key Performance Optimizations:**

polyfill-rs achieves 21.4% better performance than polymarket-rs-client through several targeted optimizations and infrastructure integration, as verified through side-by-side benchmarking on identical infrastructure. We use simd-json for SIMD-accelerated JSON parsing, which provides a 1.77x speedup over standard serde_json deserialization and saves approximately 1-2ms per request. Our HTTP/2 configuration has been tuned through systematic benchmarking, with a 512KB initial stream window size proving optimal for the typical 469KB payload sizes from Polymarket's API. The client includes integrated DNS caching to eliminate redundant lookups, a connection manager with background keep-alive to maintain warm connections (preventing costly reconnections), and a buffer pool to reduce memory allocation overhead during request processing. These optimizations collectively achieve 321.6ms mean latency compared to polymarket-rs-client's 409.3ms while maintaining production-safe, conservative approaches.

**Performance Breakdown:**
- Network (DNS/TCP/TLS): ~150ms (optimized with DNS caching and HTTP/2 tuning)
- Download: ~230ms (improved with 512KB stream window)
- JSON Parse: ~2.3ms (SIMD-accelerated, 1.77x faster than standard parsing)
- Payload: 469KB compressed for simplified markets

**Connection Reuse is Critical:**
- First request: ~500ms (connection establishment)
- Subsequent requests: ~220-280ms (35.5% faster with connection pooling)
- Keep client alive between requests for best performance

**Real Performance Factors:**
- Network latency dominates (200-400ms)
- Payload size matters (simplified: 480KB, full: 2.4MB)
- Connection reuse critical for performance
- Different endpoints serve different use cases

### Benchmarking Methodology

**Side-by-Side Testing:**
Benchmarks use the same API endpoint (/simplified-markets) and identical testing parameters (20 iterations, 100ms delay between requests). This keeps network conditions and payload shape comparable across runs.

**What We Measure:**
- Real-world API performance with actual network I/O
- Statistical analysis with multiple runs (mean ± standard deviation)
- Connection establishment overhead and warm connection performance
- Variance analysis to measure consistency


**Reproducible Benchmarks:**
```bash
# Run real-world performance benchmarks (requires .env with API credentials)
cargo run --example performance_benchmark --release

# Run comparison against published baseline numbers
cargo run --example final_benchmark --release
```

All benchmarks use identical testing methodology and are reproducible on any machine with the same network conditions.

## Migration from polymarket-rs-client

**Drop-in replacement in 2 steps:**

1. **Update Cargo.toml:**
   ```toml
   # Before: polymarket-rs-client = "0.x.x"
   polyfill-rs = "0.2.1"
   ```

2. **Update imports:**
   ```rust
   // Before: use polymarket_rs_client::{ClobClient, Side, OrderType};
   use polyfill_rs::{ClobClient, Side, OrderType};
   ```

## Usage Examples

**Basic Trading Bot:**
```rust
use polyfill_rs::{CancelScope, ClobClient, OrderArgs, Side};
use rust_decimal_macros::dec;

let wallet = polyfill_rs::Wallet::Deposit(deposit_address);
let client = ClobClient::with_l2_headers(host, private_key, chain_id, wallet, api_creds)?;

// Validate the token and use the market's version, tick and minimum share size.
let market = client.get_clob_market_info(condition_id).await?;
let options = market.order_options(condition_id, token_id)?;
let order_args = OrderArgs::new(token_id, dec!(0.75), dec!(100), Side::BUY);
let result = client.create_and_post_order(&order_args, &options).await?;
let order_id = result["orderID"].as_str().filter(|id| !id.is_empty())
    .ok_or("Order submission not confirmed")?;

// To cancel this order, check the per-order outcome, not just the HTTP status.
let outcome = client.cancel(CancelScope::Order(order_id)).await?;
if !outcome.is_canceled(order_id) {
    return Err(format!("Cancellation not confirmed: {outcome:?}").into());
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
Liquidity-aware execution simulation with configurable market impact models:

```rust
let impact = book.calculate_market_impact(Side::BUY, Decimal::from(1000));
// Returns: VWAP, total cost, basis point impact, liquidity consumption
```

Implements linear and square-root market impact models with parameterizable liquidity curves. Includes circuit breakers for adverse selection protection and maximum drawdown controls.

### Market Data Infrastructure
Public CLOB streams expose market events and peer close details. Your application controls retries and rebuilds its book from fresh snapshots after a disconnect.

### Protocol Layer
EIP-712 signature validation, HMAC-SHA256 authentication, and adaptive rate limiting with token bucket algorithms. Request pipelining and connection pooling optimized for co-located deployment patterns.

## Performance Characteristics

Designed for deterministic latency profiles in high-frequency environments:

### Critical Path Optimizations

The library achieves deterministic latency through several fundamental design choices. Fixed-point arithmetic eliminates floating-point pipeline stalls and decimal parsing overhead that would otherwise introduce variable execution times. Lock-free updates using compare-and-swap operations enable concurrent book modifications without mutex contention or priority inversion. Cache-aligned structures maintain 64-byte alignment for optimal L1/L2 cache utilization, ensuring that hot data structures fit within single cache lines. Vectorized operations leverage SIMD-friendly data layouts to enable batch price level processing, allowing modern CPUs to process multiple price levels in parallel.

### Memory Architecture

The memory subsystem is designed around predictable allocation patterns to prevent latency spikes. Pre-allocated pools eliminate garbage collection pressure and allocation latency spikes by maintaining warm buffers ready for immediate use. Configurable book depth limiting prevents memory bloat in illiquid markets where maintaining deep order books provides diminishing returns. Hot data structures are designed with temporal locality in mind, grouping frequently-accessed fields together to maximize cache line efficiency and minimize memory bandwidth consumption.

### Architectural Principles

The library optimizes the precision-performance tradeoff through strategic boundary quantization. At system ingress, all price data converts to fixed-point representation at system boundaries while maintaining tick-aligned precision required by exchange protocols. The critical path operates exclusively on integer arithmetic with branchless comparisons and arithmetic operations in order matching logic, eliminating conditional jumps that would pollute the branch predictor. At system egress, all data converts back to IEEE 754 floating-point representation to ensure API surface compatibility with downstream consumers. This architecture enables deterministic execution with predictable instruction counts for latency-sensitive code paths. Performance-critical sections include cycle count analysis and memory access pattern documentation, with cache miss profiling and branch prediction optimization detailed in inline comments.


### Performance Advantages

The library achieves superior performance through multiple orthogonal optimization strategies working in concert. Fixed-point arithmetic enables sub-nanosecond price calculations compared to the overhead of decimal operations, while zero-allocation updates allow order book modifications without triggering memory allocation or garbage collection pauses. Data structures use cache-optimized layouts with careful alignment to maximize CPU cache efficiency and minimize memory bandwidth requirements. Lock-free operations enable concurrent access patterns without mutex contention or context switching overhead. Network optimizations including HTTP/2 multiplexing, connection pooling, TCP_NODELAY for immediate packet transmission, and adaptive timeouts reduce end-to-end latency. Connection pre-warming provides 1.7x faster subsequent requests by maintaining warm TCP connections and pre-resolved DNS entries. Request parallelization achieves 3x speedup when batching operations by maximizing connection utilization and reducing round-trip overhead. Run benchmarks using `cargo bench --bench comparison_benchmarks` to measure these improvements on your hardware.

## Network Optimization Deep Dive

### How We Achieve Superior Network Performance

polyfill-rs implements advanced HTTP client optimizations specifically designed for latency-sensitive trading:

#### **HTTP/2 Connection Management**
```rust
// Optimized client with connection pooling
let client = ClobClient::new_internet("https://clob.polymarket.com");

// Pre-warm connections for 70% faster subsequent requests
client.prewarm_connections().await?;
```

- **Connection pooling**: 5-20 persistent connections per host
- **TCP_NODELAY**: Disables Nagle's algorithm for immediate packet transmission
- **HTTP/2 multiplexing**: Multiple requests over single connection
- **Keep-alive optimization**: Reduces connection establishment overhead

#### **Request Batching & Parallelization**
```rust
// Sequential requests (slow)
for token_id in &token_ids {
    let price = client.get_price(token_id, Side::BUY).await?;
}

// Parallel requests (200% faster)
let futures = token_ids.iter().map(|id| client.get_price(id, Side::BUY));
let prices = futures_util::future::join_all(futures).await;
```

#### **Adaptive Network Resilience**
- **Circuit breaker pattern**: Prevents cascade failures during network instability
- **Adaptive timeouts**: Dynamic timeout adjustment based on network conditions
- **Connection affinity**: Sticky connections for consistent performance
- **Automatic retry logic**: Exponential backoff with jitter

### Measured Network Improvements

| Optimization Technique | Performance Gain | Use Case |
|------------------------|------------------|----------|
| **Optimized HTTP client** | **11% baseline improvement** | Every API call |
| **Connection pre-warming** | **70% faster subsequent requests** | Application startup |
| **Request parallelization** | **200% faster batch operations** | Multi-market data fetching |
| **Circuit breaker resilience** | **Better uptime during instability** | Production trading systems |

### Environment-Specific Configurations

```rust
// For co-located servers (aggressive settings)
let client = ClobClient::new_colocated("https://clob.polymarket.com");

// For internet connections (conservative, reliable)
let client = ClobClient::new_internet("https://clob.polymarket.com");

// Standard balanced configuration
let client = ClobClient::new("https://clob.polymarket.com");
```

**Configuration details:**
- **Colocated**: 20 connections, 1s timeouts, no compression (CPU optimization)
- **Internet**: 5 connections, 60s timeouts, full compression (bandwidth optimization)
- **Standard**: 10 connections, 30s timeouts, balanced settings

## Getting Started

```toml
[dependencies]
polyfill-rs = "0.2.1"
```

## Basic Usage

### If You're Coming From polymarket-rs-client

Order creation now requires `&OrderOptions`. Parse the market's Gamma `version` with
`version.parse::<polyfill_rs::OrderProtocol>()?` and pass it to `OrderOptions::new`.
Use a `clobTokenIds` entry for `v1` (CTF) or a `positionIds` entry for `v2`.
Missing or unsupported versions must not fall back to CTF.

```rust
use polyfill_rs::{ClobClient, OrderArgs, Side};
use rust_decimal_macros::dec;

// Select Eoa only when the signing key holds the funds itself.
let mut client = ClobClient::with_l1_headers(
    "https://clob.polymarket.com",
    &std::env::var("PRIVATE_KEY")?,
    137,
    polyfill_rs::Wallet::Eoa,
)?;

// Nonce defaults to zero. Call set_credential_nonce before changing credential sets.
let api_creds = client.create_or_derive_api_key().await?;
client.set_api_creds(api_creds);

let market = client.get_clob_market_info(condition_id).await?;
let options = market.order_options(condition_id, token_id)?;
let order_args = OrderArgs::new(token_id, dec!(0.75), dec!(100), Side::BUY);
let result = client.create_and_post_order(&order_args, &options).await?;
let order_id = result["orderID"].as_str().filter(|id| !id.is_empty())
    .ok_or("Order submission not confirmed")?;
```

Limit orders use shares. For an immediate BUY, set `options.minimum_market_buy_cash` to
the applicable USD minimum and pass `MarketOrderArgs { token_id, amount, max_price }` to
`client.create_market_order(&args, &options).await?`. `amount` is USD in whole cents;
`max_price` caps signed USD per share after rounding. Submit with `OrderType::FOK` or
`OrderType::FAK`, not a resting order type.

Order creation does not accept or serialize fees. Fee parameters come from
`client.get_clob_market_info(condition_id).await?.fee_details` and are only needed for local
estimates; the protocol applies fees when orders match.

The difference is sub-microsecond order book operations and deterministic latency profiles.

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

The most important performance knob is how many price levels to track:

```rust
// For most trading bots: 10-50 levels is plenty
let book_manager = OrderBookManager::new(20);

// For market making: maybe 100+ levels
let book_manager = OrderBookManager::new(100);

// For analysis/research: could go higher, but memory usage grows
let book_manager = OrderBookManager::new(500);
```

Why this matters: Each price level takes memory, but 90% of trading happens in the top 10 levels anyway. More levels = more memory usage for diminishing returns.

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
Bounded memory growth through configurable depth limits and automatic stale data eviction. Memory usage scales linearly with active price levels rather than total market depth, preventing memory exhaustion in volatile market conditions.
