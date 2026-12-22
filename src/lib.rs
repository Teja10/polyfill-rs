//! Polyfill-rs: High-performance Rust client for Polymarket
//!
//! # Features
//!
//! - **High-performance order book management** with optimized data structures
//! - **Real-time market data streaming** with WebSocket support
//! - **Trade execution simulation** with slippage protection
//! - **Comprehensive error handling** with specific error types
//! - **Rate limiting and retry logic** for robust API interactions
//! - **Ethereum integration** with EIP-712 signing support
//! - **Benchmarking tools** for performance analysis
//!
//! # Quick Start
//!
//! ```rust,no_run
//! use polyfill_rs::{
//!     time::now_millis, ClobClient, OrderArgs, Side, Submission, TimeInForce, Wallet,
//! };
//! use rust_decimal_macros::dec;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut client = ClobClient::with_l1_headers(
//!         "https://clob.polymarket.com",
//!         &std::env::var("PRIVATE_KEY")?,
//!         Wallet::Eoa,
//!     )?;
//!     let api_creds = client.create_or_derive_api_key().await?;
//!     client.set_api_creds(api_creds);
//!
//!     // Every order in a market follows the same rules, so fetch them once.
//!     let market = client.get_clob_market_info("condition_id").await?;
//!     let rules = market.order_rules("condition_id", "token_id")?;
//!
//!     let args = OrderArgs::new("token_id", dec!(0.75), dec!(100), Side::BUY);
//!     let order = client.create_order(&args, &rules, now_millis())?;
//!     match client.submit(&order, TimeInForce::Gtc { post_only: true }).await? {
//!         Submission::Accepted(status) => println!("{} is {status:?}", order.id()),
//!         Submission::Rejected(reason) => println!("Rejected: {reason}"),
//!         // The order may be live: look it up or cancel it before replacing it.
//!         Submission::Unknown(error) => println!("Reconcile {}: {error}", order.id()),
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # Advanced Usage
//!
//! ```rust,no_run
//! use polyfill_rs::{ClobClient, OrderBookImpl};
//! use rust_decimal::Decimal;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Create a basic client
//!     let client = ClobClient::new("https://clob.polymarket.com");
//!
//!     // Get market data
//!     let markets = client.get_sampling_markets(None).await.unwrap();
//!     println!("Found {} markets", markets.data.len());
//!
//!     // Create an order book for high-performance operations
//!     let mut book = OrderBookImpl::new("token_id".to_string(), 100); // 100 levels depth
//!     println!("Order book created for token: {}", book.token_id);
//!
//!     Ok(())
//! }
//! ```

use tracing::info;

// Global constants
pub const DEFAULT_CHAIN_ID: u64 = 137; // Polygon
pub const DEFAULT_BASE_URL: &str = "https://clob.polymarket.com";
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_MAX_RETRIES: u32 = 3;
pub const DEFAULT_RATE_LIMIT_RPS: u32 = 100;

// Initialize logging
pub fn init() {
    tracing_subscriber::fmt::init();
    info!("Polyfill-rs initialized");
}

// Re-export main types
pub use crate::orders::{TradingApproval, Wallet};
pub use crate::types::{
    ApiCredentials,
    // Additional compatibility types
    ApiKeysResponse,
    Balance,
    BalanceAllowance,
    BalanceAsset,
    BatchMidpointRequest,
    BatchMidpointResponse,
    BatchPriceRequest,
    BatchPriceResponse,
    BookParams,
    CancelOutcome,
    CancelResponse,
    CancelScope,
    ClientConfig,
    ClientResult,
    ClobFeeDetails,
    ClobMarketDetails,
    ClobRewardRate,
    ClobRewards,
    ClobToken,
    CloseDisposition,
    // Exchange enum for multi-venue orderbook management
    Exchange,
    FillEvent,
    Market,
    MarketOrderArgs,
    MarketSnapshot,
    MarketsResponse,
    MidpointResponse,
    NegRiskResponse,
    NotificationParams,
    OpenOrder,
    OpenOrderParams,
    Order,
    OrderBook,
    OrderBookSummary,
    OrderDelta,
    OrderRequest,
    OrderRules,
    OrderStatus,
    OrderSummary,
    OrderType,
    PlacementStatus,
    PriceResponse,
    Rewards,
    Route,
    Side,
    SignedOrder,
    SimplifiedMarket,
    SimplifiedMarketsResponse,
    SocketClose,
    SpreadResponse,
    StreamMessage,
    Submission,
    TickSizeResponse,
    TimeInForce,
    Token,
    TokenPrice,
    TradeParams,
    WssAuth,
    WssSubscription,
};

// Re-export client
pub use crate::client::{ClobClient, PolyfillClient};

// Re-export compatibility types (for easy migration from polymarket-rs-client)
pub use crate::client::OrderArgs;

// Re-export error types
pub use crate::errors::{PolyfillError, Result};

// Re-export advanced components
pub use crate::book::{OrderBook as OrderBookImpl, OrderBookManager};
pub use crate::decode::Decoder;
pub use crate::fill::{
    BookUpdate, FillEngine, FillResult, QueueFillEngine, QueueFillStats, QueuedOrder,
};
#[cfg(feature = "stream")]
pub use crate::stream::{
    BookChange, BookLevel, BookMessage, MarketStream, StreamManager, WebSocketStream,
};
#[cfg(feature = "stream")]
pub use crate::transport::{RawMessage, WsTransport};

// Re-export fee estimation
pub use crate::fees::{calculate_fee, FeeRole};

// Re-export utilities
pub use crate::utils::{crypto, math, rate_limit, retry, time, url};

// Module declarations
pub mod auth;
pub mod book;
pub mod client;
#[cfg(feature = "stream")]
pub mod coinbase;
pub mod ctf;
pub mod decode;
pub mod errors;
pub mod fees;
pub mod fill;
pub mod http_config;
pub mod orders;
#[cfg(feature = "stream")]
pub mod polybolt;
#[cfg(feature = "stream")]
pub mod stream;
#[cfg(feature = "stream")]
pub mod transport;
pub mod types;
pub mod utils;

// Benchmarks
#[cfg(test)]
mod benches {
    use crate::{Exchange, OrderBookManager, OrderDelta, Side};
    use chrono::Utc;
    use criterion::{criterion_group, criterion_main};
    use rust_decimal::Decimal;
    use std::str::FromStr;

    #[allow(dead_code)]
    fn order_book_benchmark(c: &mut criterion::Criterion) {
        let book_manager = OrderBookManager::new(100);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(book_manager.get_or_create_book(Exchange::Polymarket, "test_token"));

        c.bench_function("apply_order_delta", |b| {
            b.iter(|| {
                let delta = OrderDelta {
                    token_id: "test_token".to_string(),
                    timestamp: Utc::now(),
                    side: Side::BUY,
                    price: Decimal::from_str("0.75").unwrap(),
                    size: Decimal::from_str("100.0").unwrap(),
                    sequence: 1,
                };

                let _ = rt.block_on(book_manager.apply_delta(Exchange::Polymarket, delta));
            });
        });
    }

    criterion_group!(benches, order_book_benchmark);
    criterion_main!(benches);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    #[test]
    fn test_client_creation() {
        let _client = ClobClient::new("https://test.example.com");
        // Test that the client was created successfully
        // We can't test private fields, but we can verify the client exists
        // Client creation successful
    }

    #[test]
    fn test_order_args_creation() {
        let args = OrderArgs::new(
            "test_token",
            Decimal::from_str("0.75").unwrap(),
            Decimal::from_str("100.0").unwrap(),
            Side::BUY,
        );

        assert_eq!(args.token_id, "test_token");
        assert_eq!(args.side, Side::BUY);
    }

    #[test]
    fn test_order_args_default() {
        let args = OrderArgs::default();
        assert_eq!(args.token_id, "");
        assert_eq!(args.price, Decimal::ZERO);
        assert_eq!(args.size, Decimal::ZERO);
        assert_eq!(args.side, Side::BUY);
    }
}
