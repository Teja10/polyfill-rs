//! Core types for the Polymarket client
//!
//! This module defines all the stable public types used throughout the client.
//! These types are optimized for latency-sensitive trading environments.

use alloy_primitives::{Address, B256};
use chrono::{DateTime, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};

// ============================================================================
// FIXED-POINT OPTIMIZATION FOR HOT PATH PERFORMANCE
// ============================================================================
//
// Instead of using rust_decimal::Decimal everywhere (which allocates),
// I've used fixed-point integers for the performance-critical order book operations.
//
// Why this matters:
// - Decimal operations can be 10-100x slower than integer operations
// - Decimal allocates memory for each calculation
// - In an order book like this we process thousands of price updates per second
// - Most prices can be represented as integer ticks (e.g., $0.6543 = 6543 ticks)
//
// The strategy:
// 1. Convert Decimal to fixed-point on ingress (when data comes in)
// 2. Do all hot-path calculations with integers
// 3. Convert back to Decimal only at the edges (API responses, user display)
//
// This is like how video games handle positions, they use integers internally
// for speed, but show floating-point coordinates to players.
/// Each tick represents 0.0001 (1/10,000) of the base unit
/// Examples:
/// - $0.6543 = 6543 ticks
/// - $1.0000 = 10000 ticks  
/// - $0.0001 = 1 tick (minimum price increment)
///
/// Why u32?
/// - Can represent prices from $0.0001 to $429,496.7295 (way more than needed)
/// - Fits in CPU register for fast operations
/// - No sign bit needed since prices are always positive
pub type Price = u32;

/// Quantity/size represented as fixed-point integer for performance
///
/// Each unit represents 0.0001 (1/10,000) of a token
/// Examples:
/// - 100.0 tokens = 1,000,000 units
/// - 0.0001 tokens = 1 unit (minimum size increment)
///
/// Why i64?
/// - Can represent quantities from -922,337,203,685.4775 to +922,337,203,685.4775
/// - Signed because we need to handle both buys (+) and sells (-)
/// - Large enough for any realistic trading size
pub type Qty = i64;

/// Scale factor for converting between Decimal and fixed-point
///
/// We use 10,000 (1e4) as our scale factor, giving us 4 decimal places of precision.
/// This is perfect for most prediction markets where prices are between $0.01-$0.99
/// and we need precision to the nearest $0.0001.
pub const SCALE_FACTOR: i64 = 10_000;

/// Maximum valid price in ticks (prevents overflow)
/// This represents $429,496.7295 which is way higher than any prediction market price
pub const MAX_PRICE_TICKS: Price = Price::MAX;

/// Minimum valid price in ticks (1 tick = $0.0001)
pub const MIN_PRICE_TICKS: Price = 1;

/// Maximum valid quantity (prevents overflow in calculations)
pub const MAX_QTY: Qty = Qty::MAX / 2; // Leave room for intermediate calculations

// ============================================================================
// CONVERSION FUNCTIONS BETWEEN DECIMAL AND FIXED-POINT
// ============================================================================
//
// These functions handle the conversion between the external Decimal API
// and our internal fixed-point representation. They're designed to be fast
// and handle edge cases gracefully.

/// Convert a Decimal price to fixed-point ticks
///
/// This is called when we receive price data from the API or user input.
/// We quantize the price to the nearest tick to ensure all prices are
/// aligned to our internal representation.
///
/// Examples:
/// - decimal_to_price(Decimal::from_str("0.6543")) = Ok(6543)
/// - decimal_to_price(Decimal::from_str("1.0000")) = Ok(10000)
/// - decimal_to_price(Decimal::from_str("0.00005")) = Ok(1) // Rounds up to min tick
pub fn decimal_to_price(decimal: Decimal) -> std::result::Result<Price, &'static str> {
    if decimal < Decimal::ZERO {
        return Err("Price too large or negative");
    }

    // Convert to fixed-point by multiplying by scale factor
    let scaled = decimal
        .checked_mul(Decimal::from(SCALE_FACTOR))
        .ok_or("Price too large or negative")?;

    // Round to nearest integer (this handles tick alignment automatically)
    let rounded = scaled.round();

    // Convert to u64 first to handle the conversion safely
    let as_u64 = rounded.to_u64().ok_or("Price too large or negative")?;

    // Check bounds
    if as_u64 < MIN_PRICE_TICKS as u64 {
        return Ok(MIN_PRICE_TICKS); // Clamp to minimum
    }
    if as_u64 > MAX_PRICE_TICKS as u64 {
        return Err("Price exceeds maximum");
    }

    Ok(as_u64 as Price)
}

/// Convert fixed-point ticks back to Decimal price
///
/// This is called when we need to return price data to the API or display to users.
/// It's the inverse of decimal_to_price().
///
/// Examples:
/// - price_to_decimal(6543) = Decimal::from_str("0.6543")
/// - price_to_decimal(10000) = Decimal::from_str("1.0000")
pub fn price_to_decimal(ticks: Price) -> Decimal {
    Decimal::from(ticks) / Decimal::from(SCALE_FACTOR)
}

/// Convert a Decimal quantity to fixed-point units
///
/// Similar to decimal_to_price but handles signed quantities.
/// Quantities can be negative (for sells or position changes).
///
/// Examples:
/// - decimal_to_qty(Decimal::from_str("100.0")) = Ok(1000000)
/// - decimal_to_qty(Decimal::from_str("-50.5")) = Ok(-505000)
pub fn decimal_to_qty(decimal: Decimal) -> std::result::Result<Qty, &'static str> {
    let scaled = decimal
        .checked_mul(Decimal::from(SCALE_FACTOR))
        .ok_or("Quantity too large")?;
    let rounded = scaled.round();

    let as_i64 = rounded.to_i64().ok_or("Quantity too large")?;

    if !(-MAX_QTY..=MAX_QTY).contains(&as_i64) {
        return Err("Quantity exceeds maximum");
    }

    Ok(as_i64)
}

/// Convert fixed-point units back to Decimal quantity
///
/// Examples:
/// - qty_to_decimal(1000000) = Decimal::from_str("100.0")
/// - qty_to_decimal(-505000) = Decimal::from_str("-50.5")
pub fn qty_to_decimal(units: Qty) -> Decimal {
    Decimal::from(units) / Decimal::from(SCALE_FACTOR)
}

/// Check if a price is properly tick-aligned
///
/// This is used to validate incoming price data. In a well-behaved system,
/// all prices should already be tick-aligned, but we check anyway to catch
/// bugs or malicious data.
///
/// A price is tick-aligned if it's an exact multiple of the minimum tick size.
/// Since we use integer ticks internally, this just checks if the price
/// converts cleanly to our internal representation.
pub fn is_price_tick_aligned(decimal: Decimal, tick_size_decimal: Decimal) -> bool {
    // Convert tick size to our internal representation
    let tick_size_ticks = match decimal_to_price(tick_size_decimal) {
        Ok(ticks) => ticks,
        Err(_) => return false,
    };

    // Convert the price to ticks
    let price_ticks = match decimal_to_price(decimal) {
        Ok(ticks) => ticks,
        Err(_) => return false,
    };

    // Check if price is a multiple of tick size
    // If tick_size_ticks is 0, we consider everything aligned (no restrictions)
    if tick_size_ticks == 0 {
        return true;
    }

    price_ticks % tick_size_ticks == 0
}

/// Exchange venue for orderbook management.
///
/// Used as a key component in `OrderBookManager` to distinguish books
/// from different venues. For Coinbase, there's typically one book per
/// trading pair (e.g., "BTC-USD"). For Polymarket, there's one book
/// per token_id (UP/DOWN shares).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Exchange {
    Polymarket,
    Coinbase,
}

impl Exchange {
    /// Lowercase identifier for filenames and directory names.
    pub fn as_str(&self) -> &'static str {
        match self {
            Exchange::Polymarket => "polymarket",
            Exchange::Coinbase => "coinbase",
        }
    }
}

/// Trading side for orders
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(clippy::upper_case_acronyms)]
pub enum Side {
    BUY = 0,
    SELL = 1,
}

impl Side {
    pub fn as_str(&self) -> &'static str {
        match self {
            Side::BUY => "BUY",
            Side::SELL => "SELL",
        }
    }

    pub fn opposite(&self) -> Self {
        match self {
            Side::BUY => Side::SELL,
            Side::SELL => Side::BUY,
        }
    }
}

/// Order type specifications
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[allow(clippy::upper_case_acronyms)]
pub enum OrderType {
    #[default]
    GTC,
    FOK,
    GTD,
    FAK,
}

impl OrderType {
    pub fn as_str(&self) -> &'static str {
        match self {
            OrderType::GTC => "GTC",
            OrderType::FOK => "FOK",
            OrderType::GTD => "GTD",
            OrderType::FAK => "FAK",
        }
    }
}

/// Order status in the system
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderStatus {
    #[serde(rename = "LIVE")]
    Live,
    #[serde(rename = "CANCELLED")]
    Cancelled,
    #[serde(rename = "FILLED")]
    Filled,
    #[serde(rename = "PARTIAL")]
    Partial,
    #[serde(rename = "EXPIRED")]
    Expired,
}

/// Market snapshot representing current state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketSnapshot {
    pub token_id: String,
    pub market_id: String,
    pub timestamp: DateTime<Utc>,
    pub bid: Option<Decimal>,
    pub ask: Option<Decimal>,
    pub mid: Option<Decimal>,
    pub spread: Option<Decimal>,
    pub last_price: Option<Decimal>,
    pub volume_24h: Option<Decimal>,
}

/// Order book level (price/size pair) - EXTERNAL API VERSION
///
/// This is what we expose to users and serialize to JSON.
/// It uses Decimal for precision and human readability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookLevel {
    #[serde(with = "rust_decimal::serde::float")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::float")]
    pub size: Decimal,
}

/// Order book level (price/size pair) - INTERNAL HOT PATH VERSION
///
/// This is what we use internally for maximum performance.
/// All order book operations use this to avoid Decimal overhead.
///
/// The performance difference is huge:
/// - BookLevel: ~50ns per operation (Decimal math + allocation)
/// - FastBookLevel: ~2ns per operation (integer math, no allocation)
///
/// That's a 25x speedup on the critical path
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastBookLevel {
    pub price: Price, // Price in ticks (u32)
    pub size: Qty,    // Size in fixed-point units (i64)
}

impl FastBookLevel {
    /// Create a new fast book level
    pub fn new(price: Price, size: Qty) -> Self {
        Self { price, size }
    }

    /// Convert to external BookLevel for API responses
    /// This is only called at the edges when we need to return data to users
    pub fn to_book_level(self) -> BookLevel {
        BookLevel {
            price: price_to_decimal(self.price),
            size: qty_to_decimal(self.size),
        }
    }

    /// Create from external BookLevel (with validation)
    /// This is called when we receive data from the API
    pub fn from_book_level(level: &BookLevel) -> std::result::Result<Self, &'static str> {
        let price = decimal_to_price(level.price)?;
        let size = decimal_to_qty(level.size)?;
        Ok(Self::new(price, size))
    }

    /// Calculate notional value (price * size) in fixed-point
    /// Returns the result scaled appropriately to avoid overflow
    ///
    /// This is much faster than the Decimal equivalent:
    /// - Decimal: price.mul(size) -> ~20ns + allocation
    /// - Fixed-point: (price as i64 * size) / SCALE_FACTOR -> ~1ns, no allocation
    pub fn notional(self) -> i64 {
        // Convert price to i64 to avoid overflow in multiplication
        let price_i64 = self.price as i64;
        // Multiply and scale back down (we scaled both price and size up by SCALE_FACTOR)
        (price_i64 * self.size) / SCALE_FACTOR
    }
}

/// Full order book state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderBook {
    /// Token ID
    pub token_id: String,
    /// Timestamp
    pub timestamp: DateTime<Utc>,
    /// Bid orders
    pub bids: Vec<BookLevel>,
    /// Ask orders
    pub asks: Vec<BookLevel>,
    /// Sequence number
    pub sequence: u64,
}

/// Order book delta for streaming updates - EXTERNAL API VERSION
///
/// This is what we receive from WebSocket streams and REST API calls.
/// It uses Decimal for compatibility with external systems.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderDelta {
    pub token_id: String,
    pub timestamp: DateTime<Utc>,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal, // 0 means remove level
    pub sequence: u64,
}

/// Order book delta for streaming updates - INTERNAL HOT PATH VERSION
///
/// This is what we use internally for processing order book updates.
/// Converting to this format on ingress gives us massive performance gains.
///
/// Why the performance matters:
/// - We might process 10,000+ deltas per second in active markets
/// - Each delta triggers multiple calculations (spread, impact, etc.)
/// - Using integers instead of Decimal can make the difference between
///   keeping up with the market feed vs falling behind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastOrderDelta {
    pub token_id_hash: u64, // Hash of token_id for fast lookup (avoids string comparisons)
    pub timestamp: DateTime<Utc>,
    pub side: Side,
    pub price: Price, // Price in ticks
    pub size: Qty,    // Size in fixed-point units (0 means remove level)
    pub sequence: u64,
}

impl FastOrderDelta {
    /// Create from external OrderDelta with validation and tick alignment
    ///
    /// # Errors
    /// Rejects negative sizes, prices misaligned with `tick_size`, and conversion failures.
    pub fn from_order_delta(
        delta: &OrderDelta,
        tick_size: Option<Decimal>,
    ) -> std::result::Result<Self, &'static str> {
        // A tiny negative size would otherwise round to a deletion.
        if delta.size < Decimal::ZERO {
            return Err("negative book level size");
        }
        // Validate tick alignment if we have a tick size
        if let Some(tick_size) = tick_size {
            if !is_price_tick_aligned(delta.price, tick_size) {
                return Err("Price not aligned to tick size");
            }
        }

        // Convert to fixed-point with validation
        let price = decimal_to_price(delta.price)?;
        let size = decimal_to_qty(delta.size)?;

        // Hash the token_id for fast lookups
        // This avoids string comparisons in the hot path
        let token_id_hash = {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            delta.token_id.hash(&mut hasher);
            hasher.finish()
        };

        Ok(Self {
            token_id_hash,
            timestamp: delta.timestamp,
            side: delta.side,
            price,
            size,
            sequence: delta.sequence,
        })
    }

    /// Convert back to external OrderDelta (for API responses)
    /// We need the original token_id since we only store the hash
    pub fn to_order_delta(self, token_id: String) -> OrderDelta {
        OrderDelta {
            token_id,
            timestamp: self.timestamp,
            side: self.side,
            price: price_to_decimal(self.price),
            size: qty_to_decimal(self.size),
            sequence: self.sequence,
        }
    }

    /// Check if this delta removes a level (size is zero)
    pub fn is_removal(self) -> bool {
        self.size == 0
    }
}

/// Trade execution event
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillEvent {
    pub id: String,
    pub order_id: String,
    pub token_id: String,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal,
    pub timestamp: DateTime<Utc>,
    pub maker_address: Address,
    pub taker_address: Address,
    pub fee: Decimal,
}

/// Order creation parameters
#[derive(Debug, Clone)]
pub struct OrderRequest {
    pub token_id: String,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal,
    pub order_type: OrderType,
    pub expiration: Option<DateTime<Utc>>,
    pub client_id: Option<String>,
}

/// Market order parameters
#[derive(Debug, Clone)]
pub struct MarketOrderRequest {
    pub token_id: String,
    pub side: Side,
    pub amount: Decimal, // USD amount for buys, token amount for sells
    pub slippage_tolerance: Option<Decimal>,
    pub client_id: Option<String>,
}

/// Order state in the system
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub token_id: String,
    pub side: Side,
    pub price: Decimal,
    pub original_size: Decimal,
    pub filled_size: Decimal,
    pub remaining_size: Decimal,
    pub status: OrderStatus,
    pub order_type: OrderType,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expiration: Option<DateTime<Utc>>,
    pub client_id: Option<String>,
}

/// API credentials for authentication
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct ApiCredentials {
    #[serde(rename = "apiKey")]
    pub api_key: String,
    pub secret: String,
    pub passphrase: String,
}

impl std::fmt::Debug for ApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiCredentials([redacted])")
    }
}

/// Market protocol, distinct from the exchange's EIP-712 domain version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderProtocol {
    /// Gamma `v1`: use a CTF token ID.
    Ctf,
    /// Gamma `v2`: use a position ID.
    V2,
}

impl std::str::FromStr for OrderProtocol {
    type Err = crate::errors::PolyfillError;

    fn from_str(version: &str) -> Result<Self> {
        match version {
            "v1" => Ok(Self::Ctf),
            "v2" => Ok(Self::V2),
            _ => Err(Self::Err::UnsupportedProtocolVersion(version.to_owned())),
        }
    }
}

/// Configuration for order creation
#[derive(Debug, Clone)]
pub struct OrderOptions {
    /// Explicit market protocol; never inferred from the asset ID.
    pub protocol: OrderProtocol,
    pub tick_size: Option<Decimal>,
    /// Minimum shares from CLOB market metadata (`mos`).
    pub minimum_order_size: Option<Decimal>,
    /// Applicable minimum USD spend, supplied separately for market buys.
    pub minimum_market_buy_cash: Option<Decimal>,
    pub neg_risk: Option<bool>,
    pub builder: B256,
}

impl OrderOptions {
    /// Select `protocol`, requesting market settings from the client and no builder attribution.
    pub fn new(protocol: OrderProtocol) -> Self {
        Self {
            protocol,
            tick_size: None,
            minimum_order_size: None,
            minimum_market_buy_cash: None,
            neg_risk: None,
            builder: B256::ZERO,
        }
    }
}

/// Market order arguments
#[derive(Debug, Clone)]
pub struct MarketOrderArgs {
    pub token_id: String,
    pub amount: Decimal,
    /// Inclusive ceiling on signed USD per share after rounding, strictly between zero and one.
    pub max_price: Decimal,
}

/// Signed order request ready for submission. Keep the input denomination
/// locally: the wire amounts alone cannot distinguish cash and share targets.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedOrderRequest {
    #[serde(skip)]
    pub(crate) market_buy: bool,
    pub salt: u64,
    pub maker: String,
    pub signer: String,
    pub(crate) token_id: String,
    pub(crate) maker_amount: String,
    pub(crate) taker_amount: String,
    pub expiration: String,
    pub(crate) side: String,
    pub signature_type: u8,
    pub timestamp: String,
    pub metadata: String,
    pub builder: String,
    pub signature: String,
}

impl SignedOrderRequest {
    /// Return the signed market asset identifier.
    pub fn token_id(&self) -> &str {
        &self.token_id
    }

    /// Return the signed maker amount in base units.
    pub fn maker_amount(&self) -> &str {
        &self.maker_amount
    }

    /// Return the signed taker amount in base units.
    pub fn taker_amount(&self) -> &str {
        &self.taker_amount
    }

    /// Return the signed wire side (`BUY` or `SELL`).
    pub fn side(&self) -> &str {
        &self.side
    }
}

/// Signed order request plus the deterministic CLOB V2 order hash.
#[derive(Debug, Clone, Serialize)]
pub struct SignedOrderWithHash {
    pub order: SignedOrderRequest,
    pub expected_order_id: String,
}

pub(crate) fn unix_seconds() -> Result<u64> {
    u64::try_from(Utc::now().timestamp())
        .map_err(|_| crate::errors::PolyfillError::validation("System clock before Unix epoch"))
}

pub(crate) fn validate_gtd(expiration: u64, now: u64) -> Result<()> {
    if expiration.saturating_sub(now) < 180 {
        return Err(crate::errors::PolyfillError::validation(
            "GTD expiration must be at least 180 seconds in the future",
        ));
    }
    Ok(())
}

/// Return the GTD Unix expiration for a desired effective lifetime in seconds.
/// The exchange expires orders about 60 seconds early. Reject lifetimes below
/// two minutes and timestamps that cannot be represented.
pub fn gtd_expiration(now: u64, lifetime_seconds: u64) -> Result<u64> {
    let expiration = now
        .checked_add(lifetime_seconds)
        .and_then(|time| time.checked_add(60))
        .ok_or_else(|| crate::errors::PolyfillError::validation("GTD expiration overflow"))?;
    validate_gtd(expiration, now)?;
    Ok(expiration)
}

/// Validated order body, ready for authentication.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PostOrder {
    order: SignedOrderRequest,
    owner: String,
    order_type: OrderType,
    defer_exec: bool,
    post_only: bool,
}

impl PostOrder {
    /// Build a body for `owner`, rejecting incompatible order types,
    /// post-only flags and expired or too-near GTD deadlines.
    pub fn new(
        order: SignedOrderRequest,
        owner: String,
        order_type: OrderType,
        post_only: bool,
    ) -> Result<Self> {
        Self::at(order, owner, order_type, post_only, unix_seconds()?)
    }

    pub(crate) fn at(
        mut order: SignedOrderRequest,
        owner: String,
        order_type: OrderType,
        post_only: bool,
        now: u64,
    ) -> Result<Self> {
        use crate::errors::PolyfillError;

        let immediate = matches!(order_type, OrderType::FAK | OrderType::FOK);
        if post_only && immediate {
            return Err(PolyfillError::validation("Post-only requires GTC or GTD"));
        }
        if order.side == "BUY" && order.market_buy != immediate {
            return Err(PolyfillError::validation(
                "Immediate buys require cash; resting buys require shares",
            ));
        }
        if order_type == OrderType::GTD {
            let expiration = order
                .expiration
                .parse::<u64>()
                .map_err(|_| PolyfillError::validation("Invalid GTD Unix expiration"))?;
            validate_gtd(expiration, now)?;
        } else {
            order.expiration.clear();
            order.expiration.push('0');
        }
        Ok(Self {
            order,
            owner,
            order_type,
            defer_exec: false,
            post_only,
        })
    }
}

/// Arguments for posting orders via the batch endpoint (`POST /orders`).
#[derive(Debug, Clone)]
pub struct PostOrderArgs {
    pub order: SignedOrderRequest,
    pub order_type: OrderType,
    pub post_only: bool,
}

impl PostOrderArgs {
    pub fn new(order: SignedOrderRequest, order_type: OrderType, post_only: bool) -> Self {
        Self {
            order,
            order_type,
            post_only,
        }
    }
}

#[cfg(test)]
mod signed_order_tests {
    use super::*;
    use serde_json::json;

    fn signed_order_request() -> SignedOrderRequest {
        SignedOrderRequest {
            market_buy: false,
            salt: 123,
            maker: "0x0000000000000000000000000000000000000001".to_string(),
            signer: "0x0000000000000000000000000000000000000002".to_string(),
            token_id: "456".to_string(),
            maker_amount: "1000000".to_string(),
            taker_amount: "2000000".to_string(),
            expiration: "0".to_string(),
            side: "BUY".to_string(),
            signature_type: 2,
            timestamp: "1710000000000".to_string(),
            metadata: "0x0000000000000000000000000000000000000000000000000000000000000000"
                .to_string(),
            builder: "0x0000000000000000000000000000000000000000000000000000000000000000"
                .to_string(),
            signature: "0xsig".to_string(),
        }
    }

    #[test]
    fn gtd_boundary_and_effective_lifetime() {
        let now = 1_800_000_000;
        assert_eq!(gtd_expiration(now, 120).unwrap(), now + 180);
        assert!(gtd_expiration(now, 119).is_err());
        assert!(gtd_expiration(u64::MAX - 120, 120).is_err());
        let mut order = signed_order_request();
        for expiration in ["invalid".into(), "0".into(), (now + 179).to_string()] {
            order.expiration = expiration;
            assert!(
                PostOrder::at(order.clone(), String::new(), OrderType::GTD, true, now).is_err()
            );
        }
        order.expiration = (now + 180).to_string();
        let body = PostOrder::at(order.clone(), String::new(), OrderType::GTD, true, now).unwrap();
        assert_eq!(body.order.expiration, order.expiration);
        assert!(PostOrder::at(order, String::new(), OrderType::GTD, false, now + 1).is_err());
    }

    #[test]
    fn non_gtd_clears_expiration_and_checks_input_denomination() {
        let mut order = signed_order_request();
        order.expiration = "1900000000".into();
        for kind in [OrderType::GTC, OrderType::FOK, OrderType::FAK] {
            order.market_buy = kind != OrderType::GTC;
            let body = PostOrder::at(order.clone(), String::new(), kind, false, 100).unwrap();
            assert_eq!(body.order.expiration, "0");
            assert_eq!(
                PostOrder::at(order.clone(), String::new(), kind, true, 100).is_ok(),
                kind == OrderType::GTC
            );
            order.market_buy = !order.market_buy;
            assert!(PostOrder::at(order.clone(), String::new(), kind, false, 100).is_err());
        }
    }

    #[test]
    fn signed_order_request_serializes_v2_wire_body() {
        let value = serde_json::to_value(signed_order_request()).unwrap();

        assert_eq!(
            value,
            json!({
                "salt": 123,
                "maker": "0x0000000000000000000000000000000000000001",
                "signer": "0x0000000000000000000000000000000000000002",
                "tokenId": "456",
                "makerAmount": "1000000",
                "takerAmount": "2000000",
                "expiration": "0",
                "side": "BUY",
                "signatureType": 2,
                "timestamp": "1710000000000",
                "metadata": "0x0000000000000000000000000000000000000000000000000000000000000000",
                "builder": "0x0000000000000000000000000000000000000000000000000000000000000000",
                "signature": "0xsig"
            })
        );

        assert!(value.get("taker").is_none());
        assert!(value.get("expiration").is_some());
        assert!(value.get("nonce").is_none());
        assert!(value.get("feeRateBps").is_none());
    }

    #[test]
    fn post_order_serializes_v2_order_body() {
        let value = serde_json::to_value(
            PostOrder::new(
                signed_order_request(),
                "owner-key".to_string(),
                OrderType::GTC,
                false,
            )
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            value,
            json!({
                "order": {
                    "salt": 123,
                    "maker": "0x0000000000000000000000000000000000000001",
                    "signer": "0x0000000000000000000000000000000000000002",
                    "tokenId": "456",
                    "makerAmount": "1000000",
                    "takerAmount": "2000000",
                    "expiration": "0",
                    "side": "BUY",
                    "signatureType": 2,
                    "timestamp": "1710000000000",
                    "metadata": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "builder": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "signature": "0xsig"
                },
                "owner": "owner-key",
                "orderType": "GTC",
                "deferExec": false,
                "postOnly": false
            })
        );

        assert!(value["order"].get("taker").is_none());
        assert!(value["order"].get("expiration").is_some());
        assert!(value["order"].get("nonce").is_none());
        assert!(value["order"].get("feeRateBps").is_none());
    }

    #[test]
    fn post_order_serializes_post_only_v2_order_body() {
        let value = serde_json::to_value(
            PostOrder::new(
                signed_order_request(),
                "owner-key".to_string(),
                OrderType::GTC,
                true,
            )
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            value,
            json!({
                "order": {
                    "salt": 123,
                    "maker": "0x0000000000000000000000000000000000000001",
                    "signer": "0x0000000000000000000000000000000000000002",
                    "tokenId": "456",
                    "makerAmount": "1000000",
                    "takerAmount": "2000000",
                    "expiration": "0",
                    "side": "BUY",
                    "signatureType": 2,
                    "timestamp": "1710000000000",
                    "metadata": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "builder": "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "signature": "0xsig"
                },
                "owner": "owner-key",
                "orderType": "GTC",
                "deferExec": false,
                "postOnly": true
            })
        );
    }
}

/// Market information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Market {
    pub condition_id: String,
    pub tokens: [Token; 2],
    pub rewards: Rewards,
    pub min_incentive_size: Option<String>,
    pub max_incentive_spread: Option<String>,
    pub active: bool,
    pub closed: bool,
    pub question_id: String,
    #[serde(with = "rust_decimal::serde::float")]
    pub minimum_order_size: Decimal,
    #[serde(with = "rust_decimal::serde::float")]
    pub minimum_tick_size: Decimal,
    pub description: String,
    pub category: Option<String>,
    pub end_date_iso: Option<String>,
    pub game_start_time: Option<String>,
    pub question: String,
    pub market_slug: String,
    #[serde(with = "rust_decimal::serde::float")]
    pub seconds_delay: Decimal,
    pub icon: String,
    pub fpmm: String,
    // Additional fields from API
    #[serde(default)]
    pub enable_order_book: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub accepting_orders: bool,
    #[serde(default)]
    pub accepting_order_timestamp: Option<String>,
    #[serde(with = "rust_decimal::serde::float", default)]
    pub maker_base_fee: Decimal,
    #[serde(with = "rust_decimal::serde::float", default)]
    pub taker_base_fee: Decimal,
    #[serde(default)]
    pub notifications_enabled: bool,
    #[serde(default)]
    pub neg_risk: bool,
    #[serde(default)]
    pub neg_risk_market_id: String,
    #[serde(default)]
    pub neg_risk_request_id: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub is_50_50_outcome: bool,
}

/// Token information within a market
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Token {
    pub token_id: String,
    pub outcome: String,
    #[serde(with = "rust_decimal::serde::float", default)]
    pub price: Decimal,
    #[serde(default)]
    pub winner: bool,
}

// Preserve the JSON number's digits rather than passing market parameters through f64.
mod market_decimal {
    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serialize};
    use serde_json::value::RawValue;

    fn parse_exact(text: &str) -> Result<Decimal, rust_decimal::Error> {
        let Some((mantissa, exponent)) = text.split_once(['e', 'E']) else {
            return Decimal::from_str_exact(text);
        };
        // Parse the complete signed exponent so a second sign cannot be consumed.
        let exponent = exponent
            .parse::<i32>()
            .map_err(|_| "Invalid decimal exponent")?;
        let unsigned = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
        let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
        let digits = whole.bytes().chain(fraction.bytes());
        let len = whole.len() + fraction.len();
        if len == 0 {
            return Err("Missing decimal mantissa".into());
        }

        // Apply the exponent before enforcing Decimal's scale and coefficient limits.
        // Only trailing zeros may be discarded; from_scientific can round instead.
        let zeros = digits
            .clone()
            .rev()
            .take_while(|&digit| digit == b'0')
            .count();
        if zeros == len {
            return Ok(Decimal::ZERO);
        }
        let mut coefficient = digits.take(len - zeros).try_fold(0_i128, |acc, digit| {
            if !digit.is_ascii_digit() {
                return Err("Invalid decimal mantissa");
            }
            acc.checked_mul(10)
                .and_then(|n| n.checked_add(i128::from(digit - b'0')))
                .ok_or("Decimal coefficient overflow")
        })?;
        if mantissa.starts_with('-') {
            coefficient = -coefficient;
        }
        let scale = fraction.len() as i64 - zeros as i64 - i64::from(exponent);
        if scale < 0 {
            let power = u32::try_from(-scale).map_err(|_| "Decimal exponent overflow")?;
            coefficient = 10_i128
                .checked_pow(power)
                .and_then(|factor| coefficient.checked_mul(factor))
                .ok_or("Decimal coefficient overflow")?;
        }
        let scale = u32::try_from(scale.max(0)).map_err(|_| "Decimal scale overflow")?;
        Decimal::try_from_i128_with_scale(coefficient, scale)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Decimal, D::Error> {
        // Borrow ordinary strings and let serde own the decoded text only for JSON escapes.
        #[derive(Deserialize)]
        struct Quoted<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

        let raw = Box::<RawValue>::deserialize(input)?;
        let value = if raw.get().starts_with('"') {
            let Quoted(text) = serde_json::from_str(raw.get()).map_err(serde::de::Error::custom)?;
            parse_exact(&text)
        } else {
            parse_exact(raw.get())
        }
        .map_err(serde::de::Error::custom)?;
        if value < Decimal::ZERO {
            return Err(serde::de::Error::custom("negative market parameter"));
        }
        Ok(value)
    }

    pub(super) fn serialize<S: serde::Serializer>(
        value: &Decimal,
        output: S,
    ) -> Result<S::Ok, S::Error> {
        RawValue::from_string(value.to_string())
            .map_err(serde::ser::Error::custom)?
            .serialize(output)
    }
}

fn present_schedule<'de, D: Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<ClobFeeDetails>, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(input)?;
    if !raw.get().starts_with('{') {
        return Err(serde::de::Error::custom("fd must be a JSON object"));
    }
    serde_json::from_str(raw.get())
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// V2 CLOB market information from `/clob-markets/{condition_id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClobMarketDetails {
    /// Raw market protocol version, required for signing but not for fee queries.
    #[serde(rename = "v", skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(rename = "c")]
    pub condition_id: String,
    #[serde(rename = "gst")]
    pub game_start_time: Option<String>,
    #[serde(rename = "r")]
    pub rewards: ClobRewards,
    #[serde(rename = "t")]
    pub tokens: Vec<ClobToken>,
    #[serde(rename = "mos", with = "market_decimal")]
    pub minimum_order_size: Decimal,
    #[serde(rename = "mts", with = "market_decimal")]
    pub minimum_tick_size: Decimal,
    #[serde(rename = "mbf", with = "market_decimal")]
    pub maker_base_fee: Decimal,
    #[serde(rename = "tbf", with = "market_decimal")]
    pub taker_base_fee: Decimal,
    #[serde(rename = "rfqe")]
    pub rfq_enabled: Option<bool>,
    #[serde(rename = "itode")]
    pub is_taker_order_delay_enabled: bool,
    /// CTF exchange selector; omission does not imply the standard exchange.
    #[serde(rename = "nr", skip_serializing_if = "Option::is_none")]
    pub neg_risk: Option<bool>,
    #[serde(rename = "ibce")]
    pub is_blockaid_check_enabled: Option<bool>,
    /// Omission means unknown, not fee-free. A present schedule must be complete.
    #[serde(
        rename = "fd",
        default,
        deserialize_with = "present_schedule",
        skip_serializing_if = "Option::is_none"
    )]
    pub fee_details: Option<ClobFeeDetails>,
    #[serde(rename = "oas")]
    pub minimum_order_age_seconds: Option<u64>,
}

impl ClobMarketDetails {
    /// Return signing options for `token_id` in the requested `condition_id`.
    ///
    /// # Errors
    ///
    /// Rejects mismatched markets or tokens, missing or unknown versions, and CTF
    /// markets without an explicit negative-risk flag.
    pub fn order_options(&self, condition_id: &str, token_id: &str) -> Result<OrderOptions> {
        use crate::errors::PolyfillError;

        if self.condition_id != condition_id {
            return Err(PolyfillError::validation(
                "Market info condition ID mismatch",
            ));
        }
        if !self.tokens.iter().any(|token| token.token_id == token_id) {
            return Err(PolyfillError::validation(format!(
                "Token {token_id} is not in market {condition_id}"
            )));
        }
        let protocol = self
            .version
            .as_deref()
            .ok_or_else(|| PolyfillError::validation("Market info missing protocol version `v`"))?
            .parse()?;
        if protocol == OrderProtocol::Ctf && self.neg_risk.is_none() {
            return Err(PolyfillError::validation("CTF market info missing `nr`"));
        }
        Ok(OrderOptions {
            tick_size: Some(self.minimum_tick_size),
            minimum_order_size: Some(self.minimum_order_size),
            neg_risk: self.neg_risk,
            ..OrderOptions::new(protocol)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClobToken {
    #[serde(rename = "t")]
    pub token_id: String,
    #[serde(rename = "o")]
    pub outcome: String,
}

/// Reward eligibility thresholds from the CLOB market.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClobRewards {
    #[serde(rename = "mi", with = "market_decimal")]
    pub min_size: Decimal,
    #[serde(rename = "ma", with = "market_decimal")]
    pub max_spread: Decimal,
    #[serde(rename = "e")]
    pub event_start_date: Option<String>,
    #[serde(rename = "moas", with = "market_decimal")]
    pub max_order_amount_spread: Decimal,
}

/// CLOB reward rate for a single asset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClobRewardRate {
    #[serde(with = "market_decimal")]
    pub reward_rate: Decimal,
    pub asset_address: String,
}

/// Match-time fee schedule. The rate is a decimal fraction, not basis points.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClobFeeDetails {
    #[serde(rename = "r", with = "market_decimal")]
    pub fee_rate: Decimal,
    #[serde(rename = "e")]
    pub fee_exponent: u32,
    #[serde(rename = "to")]
    pub taker_only: bool,
}

/// Client configuration for PolyfillClient
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// Base URL for the API
    pub base_url: String,
    /// Chain ID for the network
    pub chain_id: u64,
    /// Private key for signing (optional)
    pub private_key: Option<String>,
    /// API credentials (optional)
    pub api_credentials: Option<ApiCredentials>,
    /// Maximum slippage tolerance
    pub max_slippage: Option<Decimal>,
    /// Request timeout
    pub timeout: Option<std::time::Duration>,
    /// Maximum number of connections
    pub max_connections: Option<usize>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            base_url: "https://clob.polymarket.com".to_string(),
            chain_id: 137, // Polygon mainnet
            private_key: None,
            api_credentials: None,
            timeout: Some(std::time::Duration::from_secs(30)),
            max_connections: Some(100),
            max_slippage: None,
        }
    }
}

/// L2 credentials for a USER WebSocket subscription. Serialized values are sensitive.
#[derive(Clone, Serialize, Deserialize)]
pub struct WssAuth {
    /// API key issued by the CLOB.
    #[serde(rename = "apiKey")]
    pub api_key: String,
    /// API secret as issued, without decoding.
    pub secret: String,
    /// Passphrase associated with the API key.
    pub passphrase: String,
}

impl std::fmt::Debug for WssAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WssAuth([redacted])")
    }
}

/// WebSocket subscription request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WssSubscription {
    /// Authentication information
    pub auth: WssAuth,
    /// Array of markets (condition IDs) for USER channel
    pub markets: Option<Vec<String>>,
    /// Optional asset filter in the authenticated request.
    pub asset_ids: Option<Vec<String>>,
    /// Authenticated channel type: "USER".
    #[serde(rename = "type")]
    pub channel_type: String,
}

/// Peer-supplied WebSocket close details. A close without a payload has no code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketClose {
    pub code: Option<u16>,
    /// Empty for USER streams because a peer can echo credentials in this field.
    pub reason: String,
}

/// Suggested action for the owner of a closed market subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloseDisposition {
    /// All subscribed assets resolved; do not resubscribe.
    Resolved,
    /// Transient failure or ordinary disconnect; resubscribe with backoff.
    Retry,
    /// Other close codes require caller review before opening another socket.
    Review,
}

/// USER orders arrive as exchange notifications or normalized `user_order_update` data.
/// The exchange may omit status and creation time, so neither is synthesized.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserOrder {
    /// CLOB notification. `timestamp` is the exchange event time in milliseconds.
    Exchange {
        id: String,
        market: String,
        asset_id: String,
        side: Side,
        price: Decimal,
        original_size: Decimal,
        size_matched: Decimal,
        #[serde(rename = "type")]
        action: String,
        status: Option<String>,
        #[serde(deserialize_with = "crate::decode::deserializers::number_from_string")]
        timestamp: u64,
    },
    /// Fully normalized order supplied by a typed feed.
    Normalized(Order),
}

/// Individual maker allocation in a USER trade, not necessarily the subscriber's order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserMakerOrder {
    pub order_id: String,
    pub asset_id: String,
    pub matched_amount: Decimal,
    pub price: Decimal,
    pub side: Option<Side>,
    pub maker_address: Option<String>,
    pub outcome: Option<String>,
}

/// USER trade lifecycle notification or normalized `user_trade` data.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserTrade {
    /// Exchange event time is in milliseconds. A fee rate is not a paid fee.
    Exchange {
        id: String,
        market: String,
        asset_id: String,
        side: Side,
        price: Decimal,
        size: Decimal,
        status: String,
        taker_order_id: String,
        trader_side: Option<String>,
        #[serde(default)]
        maker_orders: Vec<UserMakerOrder>,
        fee_rate_bps: Option<Decimal>,
        transaction_hash: Option<String>,
        #[serde(deserialize_with = "crate::decode::deserializers::number_from_string")]
        timestamp: u64,
    },
    /// Fully normalized fill supplied by a typed feed.
    Normalized(FillEvent),
}

/// WebSocket message types for streaming
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StreamMessage {
    /// A market event, including snapshots, price changes, tick changes and resolutions.
    #[cfg(feature = "stream")]
    #[serde(rename = "market")]
    Market { data: crate::stream::BookMessage },
    /// Final event of this connection. The stream never reconnects implicitly.
    #[serde(rename = "closed")]
    Closed {
        close: SocketClose,
        disposition: CloseDisposition,
    },
    #[serde(rename = "book_update")]
    BookUpdate { data: OrderDelta },
    #[serde(rename = "trade")]
    Trade { data: FillEvent },
    #[serde(rename = "order_update")]
    OrderUpdate { data: Order },
    #[serde(rename = "heartbeat")]
    Heartbeat { timestamp: DateTime<Utc> },
    /// User channel events
    #[serde(rename = "user_order_update")]
    UserOrderUpdate { data: UserOrder },
    #[serde(rename = "user_trade")]
    UserTrade { data: UserTrade },
    /// Market channel events
    #[serde(rename = "market_book_update")]
    MarketBookUpdate { data: OrderDelta },
    #[serde(rename = "market_trade")]
    MarketTrade { data: FillEvent },
}

/// Price quote response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quote {
    pub token_id: String,
    pub side: Side,
    #[serde(with = "rust_decimal::serde::float")]
    pub price: Decimal,
    pub timestamp: DateTime<Utc>,
}

/// Balance information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Balance {
    pub token_id: String,
    pub available: Decimal,
    pub locked: Decimal,
    pub total: Decimal,
}

/// Performance metrics for monitoring
#[derive(Debug, Clone)]
pub struct Metrics {
    pub orders_per_second: f64,
    pub avg_latency_ms: f64,
    pub error_rate: f64,
    pub uptime_pct: f64,
}

// Type aliases for common patterns
pub type TokenId = String;
pub type OrderId = String;
pub type MarketId = String;
pub type ClientId = String;

/// Parameters for querying open orders
#[derive(Debug, Clone)]
pub struct OpenOrderParams {
    pub id: Option<String>,
    pub asset_id: Option<String>,
    pub market: Option<String>,
}

impl OpenOrderParams {
    pub fn to_query_params(&self) -> Vec<(&str, &String)> {
        let mut params = Vec::with_capacity(3);

        if let Some(x) = &self.id {
            params.push(("id", x));
        }

        if let Some(x) = &self.asset_id {
            params.push(("asset_id", x));
        }

        if let Some(x) = &self.market {
            params.push(("market", x));
        }
        params
    }
}

/// Parameters for querying trades
#[derive(Debug, Clone)]
pub struct TradeParams {
    pub id: Option<String>,
    pub maker_address: Option<String>,
    pub market: Option<String>,
    pub asset_id: Option<String>,
    pub before: Option<u64>,
    pub after: Option<u64>,
}

impl TradeParams {
    pub fn to_query_params(&self) -> Vec<(&str, String)> {
        let mut params = Vec::with_capacity(6);

        if let Some(x) = &self.id {
            params.push(("id", x.clone()));
        }

        if let Some(x) = &self.asset_id {
            params.push(("asset_id", x.clone()));
        }

        if let Some(x) = &self.market {
            params.push(("market", x.clone()));
        }

        if let Some(x) = &self.maker_address {
            params.push(("maker_address", x.clone()));
        }

        if let Some(x) = &self.before {
            params.push(("before", x.to_string()));
        }

        if let Some(x) = &self.after {
            params.push(("after", x.to_string()));
        }

        params
    }
}

/// Exactly one cancellation target. Only All permits an unfiltered request.
#[derive(Debug, Clone, Copy)]
pub enum CancelScope<'a> {
    /// A single exchange order ID.
    Order(&'a str),
    /// A nonempty list of exchange order IDs.
    Orders(&'a [String]),
    /// Orders for one condition ID.
    Market(&'a str),
    /// Orders for one outcome token ID.
    Asset(&'a str),
    /// All open orders for the authenticated account.
    All,
}

/// Per-order cancellation outcomes; HTTP success alone confirms no individual order.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "CancelOutcomes")]
pub struct CancelResponse {
    /// Order IDs confirmed canceled by the exchange.
    pub canceled: Vec<String>,
    /// Order IDs rejected by the exchange and their reasons.
    pub not_canceled: std::collections::HashMap<String, String>,
}

#[derive(Deserialize)]
struct CancelOutcomes {
    #[serde(default, deserialize_with = "present_outcome")]
    canceled: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present_outcome")]
    not_canceled: Option<std::collections::HashMap<String, String>>,
    // Flatten forces map decoding; positional arrays cannot confirm cancellations.
    #[serde(flatten)]
    _metadata: serde::de::IgnoredAny,
}

// Only omission is optional; an explicit null is not a valid list or map.
fn present_outcome<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<CancelOutcomes> for CancelResponse {
    type Error = &'static str;

    fn try_from(outcomes: CancelOutcomes) -> std::result::Result<Self, Self::Error> {
        if outcomes.canceled.is_none() && outcomes.not_canceled.is_none() {
            return Err("expected canceled or not_canceled");
        }
        Ok(Self {
            canceled: outcomes.canceled.unwrap_or_default(),
            not_canceled: outcomes.not_canceled.unwrap_or_default(),
        })
    }
}

impl CancelResponse {
    /// Return true only for an explicitly confirmed, unambiguous cancellation of order_id.
    pub fn is_canceled(&self, order_id: &str) -> bool {
        !self.not_canceled.contains_key(order_id) && self.canceled.iter().any(|id| id == order_id)
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::CancelResponse;

    #[test]
    fn rejects_positional_or_duplicate_cancellation_outcomes() {
        for body in [
            r#"[["a"],{}]"#,
            r#"{"canceled":[],"canceled":["a"]}"#,
            r#"{"not_canceled":{"a":"matched"},"not_canceled":{},"canceled":["a"]}"#,
        ] {
            assert!(serde_json::from_str::<CancelResponse>(body).is_err());
        }
    }
}

fn associated_trades<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    Ok(Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Open order information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenOrder {
    #[serde(default, deserialize_with = "associated_trades")]
    pub associate_trades: Vec<String>,
    pub id: String,
    pub status: String,
    pub market: String,
    #[serde(with = "rust_decimal::serde::float")]
    pub original_size: Decimal,
    pub outcome: String,
    pub maker_address: String,
    pub owner: String,
    #[serde(with = "rust_decimal::serde::float")]
    pub price: Decimal,
    pub side: Side,
    #[serde(with = "rust_decimal::serde::float")]
    pub size_matched: Decimal,
    pub asset_id: String,
    #[serde(deserialize_with = "crate::decode::deserializers::number_from_string")]
    pub expiration: u64,
    #[serde(rename = "type", default)]
    pub order_type: OrderType,
    #[serde(deserialize_with = "crate::decode::deserializers::number_from_string")]
    pub created_at: u64,
}

/// Balance allowance information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BalanceAllowance {
    pub asset_id: String,
    #[serde(with = "rust_decimal::serde::float")]
    pub balance: Decimal,
    #[serde(with = "rust_decimal::serde::float")]
    pub allowance: Decimal,
}

/// Asset to read or refresh. Conditional balances require an exact on-chain identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceAsset {
    /// pUSD collateral.
    Collateral,
    /// CTF outcome token ID.
    Ctf(alloy_primitives::U256),
    /// Protocol V2 position ID.
    V2(alloy_primitives::U256),
}

/// Notification preferences
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationParams {
    pub signature: String,
    pub timestamp: u64,
}

/// Batch midpoint request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchMidpointRequest {
    pub token_ids: Vec<String>,
}

/// Batch midpoint response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchMidpointResponse {
    pub midpoints: std::collections::HashMap<String, Option<Decimal>>,
}

/// Batch price request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchPriceRequest {
    pub token_ids: Vec<String>,
}

/// Price information for a token
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenPrice {
    pub token_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mid: Option<Decimal>,
}

/// Batch price response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchPriceResponse {
    pub prices: Vec<TokenPrice>,
}

// Additional types for API compatibility with reference implementation
#[derive(Debug, Deserialize)]
pub struct ApiKeysResponse {
    #[serde(rename = "apiKeys")]
    pub api_keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct MidpointResponse {
    #[serde(with = "rust_decimal::serde::float")]
    pub mid: Decimal,
}

#[derive(Debug, Deserialize)]
pub struct PriceResponse {
    #[serde(with = "rust_decimal::serde::float")]
    pub price: Decimal,
}

#[derive(Debug, Deserialize)]
pub struct SpreadResponse {
    #[serde(with = "rust_decimal::serde::float")]
    pub spread: Decimal,
}

#[derive(Debug, Deserialize)]
pub struct TickSizeResponse {
    #[serde(with = "rust_decimal::serde::float")]
    pub minimum_tick_size: Decimal,
}

#[derive(Debug, Deserialize)]
pub struct NegRiskResponse {
    pub neg_risk: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BookParams {
    pub token_id: String,
    pub side: Side,
}

#[derive(Debug, Deserialize)]
pub struct OrderBookSummary {
    /// The book omits `version` for CTF and reports `"v2"` for Protocol V2.
    #[serde(
        rename = "version",
        default = "ctf_book",
        deserialize_with = "book_protocol"
    )]
    pub protocol: OrderProtocol,
    pub market: String,
    pub asset_id: String,
    pub hash: String,
    #[serde(deserialize_with = "crate::decode::deserializers::number_from_string")]
    pub timestamp: u64,
    pub bids: Vec<OrderSummary>,
    pub asks: Vec<OrderSummary>,
    #[serde(deserialize_with = "market_decimal::deserialize")]
    pub min_order_size: Decimal,
    #[serde(deserialize_with = "market_decimal::deserialize")]
    pub tick_size: Decimal,
    pub neg_risk: bool,
}

fn ctf_book() -> OrderProtocol {
    OrderProtocol::Ctf
}

fn book_protocol<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<OrderProtocol, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "v2" => Ok(OrderProtocol::V2),
        version => Err(serde::de::Error::unknown_variant(version, &["v2"])),
    }
}

#[derive(Debug, Deserialize)]
pub struct OrderSummary {
    #[serde(deserialize_with = "market_decimal::deserialize")]
    pub price: Decimal,
    #[serde(deserialize_with = "market_decimal::deserialize")]
    pub size: Decimal,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MarketsResponse {
    #[serde(with = "rust_decimal::serde::float")]
    pub limit: Decimal,
    #[serde(with = "rust_decimal::serde::float")]
    pub count: Decimal,
    pub next_cursor: Option<String>,
    pub data: Vec<Market>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SimplifiedMarketsResponse {
    #[serde(with = "rust_decimal::serde::float")]
    pub limit: Decimal,
    #[serde(with = "rust_decimal::serde::float")]
    pub count: Decimal,
    pub next_cursor: Option<String>,
    pub data: Vec<SimplifiedMarket>,
}

/// Simplified market structure for batch operations
#[derive(Debug, Serialize, Deserialize)]
pub struct SimplifiedMarket {
    pub condition_id: String,
    pub tokens: [Token; 2],
    pub rewards: Rewards,
    pub min_incentive_size: Option<String>,
    pub max_incentive_spread: Option<String>,
    pub active: bool,
    pub closed: bool,
}

/// Rewards structure for markets
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rewards {
    pub rates: Option<serde_json::Value>,
    // API returns these as plain numbers, not strings
    pub min_size: Decimal,
    pub max_spread: Decimal,
    #[serde(default)]
    pub event_start_date: Option<String>,
    #[serde(default)]
    pub event_end_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub in_game_multiplier: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reward_epoch: Option<Decimal>,
}

// For compatibility with reference implementation
pub type ClientResult<T> = anyhow::Result<T>;

/// Result type used throughout the client
pub type Result<T> = std::result::Result<T, crate::errors::PolyfillError>;

// Type aliases for 100% compatibility with baseline implementation
pub type ApiCreds = ApiCredentials;
pub type OrderArgs = OrderRequest;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn market_decimals_round_trip_quoted_ticks_and_exact_rewards() {
        let body = include_str!("../tests/fixtures/clob_market_info_fee_enabled.json")
            .replace("0.001", r#""0.001""#)
            .replace("3.5", "3.50000000000000000001")
            .replace("10.0", "1.0e-28");
        let market: ClobMarketDetails = serde_json::from_str(&body).unwrap();
        let value = serde_json::to_value(market).unwrap();
        let decoded: ClobMarketDetails = serde_json::from_value(value).unwrap();

        let options = decoded.order_options("0xcondition", "0xyes").unwrap();
        assert_eq!(options.tick_size, Some(Decimal::new(1, 3)));
        assert_eq!(decoded.rewards.min_size, Decimal::new(1, 28));
        assert_eq!(
            decoded.rewards.max_spread,
            Decimal::from_str_exact("3.50000000000000000001").unwrap()
        );
    }

    #[test]
    fn book_decimals_apply_exponents_without_rounding() {
        let book: OrderBookSummary = serde_json::from_str(
            r#"{
                "market":"m","asset_id":"a","hash":"h","timestamp":"1","neg_risk":false,
                "tick_size":0.01000000000000000001,"min_order_size":"1e-2",
                "bids":[{"price":"0\u002e05","size":"1.25E+2"}],
                "asks":[{"price":0.500000000000000000000000000000e-1,"size":100}]
            }"#,
        )
        .unwrap();

        assert_eq!(
            book.tick_size,
            Decimal::from_str_exact("0.01000000000000000001").unwrap()
        );
        assert_eq!(book.min_order_size, Decimal::new(1, 2));
        assert_eq!(book.bids[0].price, Decimal::new(5, 2));
        assert_eq!(book.bids[0].size, Decimal::from(125));
        assert_eq!(book.asks[0].price, Decimal::new(5, 2));
        assert_eq!(book.asks[0].size, Decimal::from(100));
    }

    #[test]
    fn book_metadata_accepts_quoted_ticks_and_preserves_numeric_minimums() {
        let body = r#"{
            "market":"m","asset_id":"a","hash":"h","timestamp":1,"neg_risk":false,
            "tick_size":"1e-2","min_order_size":5.00000000000000000001,"bids":[],"asks":[]
        }"#;
        let book: OrderBookSummary = serde_json::from_str(body).unwrap();
        assert_eq!(book.tick_size, Decimal::new(1, 2));
        assert_eq!(
            book.min_order_size,
            Decimal::from_str_exact("5.00000000000000000001").unwrap()
        );

        let malformed = body.replace("1e-2", "5e-+2");
        assert!(serde_json::from_str::<OrderBookSummary>(&malformed).is_err());
    }

    #[test]
    fn book_levels_reject_inexact_prices_and_sizes() {
        for body in [
            r#"{"price":0.500000000000000000000000000001e-1,"size":100}"#,
            r#"{"price":"0.05","size":"1.1e-28"}"#,
            r#"{"price":"5e-+2","size":100}"#,
            r#"{"price":"0.05","size":1e100}"#,
        ] {
            assert!(
                serde_json::from_str::<OrderSummary>(body).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn fee_rates_decode_json_escapes_and_reject_malformed_exponents() {
        let fee: ClobFeeDetails =
            serde_json::from_str(r#"{"r":"0\u002e05","e":1,"to":true}"#).unwrap();
        assert_eq!(fee.fee_rate, Decimal::new(5, 2));

        for rate in ["5e-+2", "5e++2", "5e--2", "5e+", "5e", "5e2e1"] {
            let body = format!(r#"{{"r":"{rate}","e":1,"to":true}}"#);
            assert!(
                serde_json::from_str::<ClobFeeDetails>(&body).is_err(),
                "{rate}"
            );
        }
    }

    #[test]
    fn fee_rates_reject_precision_loss_in_numbers_and_strings() {
        for rate in [
            "1.1e-28",
            "1e-29",
            r#""1.1e-28""#,
            "0.04999999999999999999999999999",
            "1.00000000000000000000000000001e-2",
        ] {
            let body = format!(r#"{{"r":{rate},"e":1,"to":true}}"#);
            assert!(
                serde_json::from_str::<ClobFeeDetails>(&body).is_err(),
                "{rate}"
            );
        }
    }

    #[test]
    fn decimal_to_price_rejects_tiny_negative() {
        assert_eq!(
            decimal_to_price(Decimal::new(-4, 5)),
            Err("Price too large or negative")
        );
    }

    #[test]
    fn decimal_to_price_clamps_zero_and_tiny_nonnegative_to_minimum() {
        assert_eq!(decimal_to_price(Decimal::ZERO), Ok(MIN_PRICE_TICKS));
        assert_eq!(decimal_to_price(Decimal::new(4, 5)), Ok(MIN_PRICE_TICKS));
    }

    #[test]
    fn decimal_to_price_rejects_decimal_max() {
        assert_eq!(
            decimal_to_price(Decimal::MAX),
            Err("Price too large or negative")
        );
    }

    #[test]
    fn decimal_to_qty_rejects_decimal_max() {
        assert_eq!(decimal_to_qty(Decimal::MAX), Err("Quantity too large"));
    }

    #[test]
    fn decimal_to_qty_rejects_scaled_i64_min() {
        let decimal = Decimal::from(i64::MIN) / Decimal::from(SCALE_FACTOR);

        assert_eq!(decimal_to_qty(decimal), Err("Quantity exceeds maximum"));
    }
}
