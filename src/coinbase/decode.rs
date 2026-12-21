//! Coinbase message decoding
//!
//! Fast parsing of Coinbase WebSocket messages using SIMD-accelerated JSON
//! parsing when available, with serde_json fallback.

use crate::coinbase::types::*;
use crate::errors::{PolyfillError, Result};
use crate::types::{decimal_to_price, decimal_to_qty, Price, Qty, Side, MAX_QTY, SCALE_FACTOR};
use rust_decimal::Decimal;
use serde_json::Value;

fn parse_decimal(value: &str) -> Result<Decimal> {
    Decimal::from_str_exact(value)
        .map_err(|e| PolyfillError::parse(format!("Invalid Coinbase level: {e}"), None))
}

/// Parse without rounding: a sub-tick BTC size is not a deletion.
pub(super) fn exact_level(price: &str, size: &str) -> Result<(Decimal, Decimal)> {
    Ok((positive_price(price)?, nonnegative_size(size)?))
}

fn positive_price(value: &str) -> Result<Decimal> {
    let price = parse_decimal(value)?;
    if price <= Decimal::ZERO {
        return Err(PolyfillError::parse("Nonpositive Coinbase price", None));
    }
    Ok(price)
}

fn nonnegative_size(value: &str) -> Result<Decimal> {
    let size = parse_decimal(value)?;
    if size < Decimal::ZERO || size > Decimal::from(MAX_QTY / SCALE_FACTOR + 1) {
        return Err(PolyfillError::parse("Invalid Coinbase size", None));
    }
    Ok(size)
}

// Bound before scaling: Decimal multiplication can overflow even before
// the legacy converter checks its integer range.
fn price_ticks(price: Decimal) -> Option<Price> {
    if price > Decimal::from(u32::MAX) {
        return None;
    }
    decimal_to_price(price).ok()
}

fn quantity_units(size: Decimal) -> Result<Qty> {
    decimal_to_qty(size).map_err(|e| PolyfillError::parse(e, None))
}

/// Only out-of-range prices are omitted from the legacy four-place view.
pub(super) fn project_level(price: Decimal, size: Decimal) -> Result<Option<(Price, Qty)>> {
    let units = quantity_units(size)?;
    Ok(price_ticks(price).map(|ticks| (ticks, units)))
}

/// Parse a price string to fixed-point ticks
///
/// Coinbase sends prices as strings like "94123.45"
/// We convert to our internal tick representation (4 decimal places)
///
/// Note: BTC prices can be large (~$100k) but still fit in u32 ticks
/// Max representable: $429,496.7295 (sufficient for BTC)
pub fn parse_price(s: &str) -> Result<Price> {
    price_ticks(positive_price(s)?)
        .ok_or_else(|| PolyfillError::parse("Coinbase price exceeds tick range", None))
}

/// Parse a size string to fixed-point quantity
///
/// Coinbase sends sizes as strings like "0.00123456"
/// We convert to our internal representation (4 decimal places)
pub fn parse_size(s: &str) -> Result<Qty> {
    quantity_units(nonnegative_size(s)?)
}

/// Parse side string ("buy" or "sell") to Side enum
pub fn parse_side(s: &str) -> Result<Side> {
    match s {
        "buy" => Ok(Side::BUY),
        "sell" => Ok(Side::SELL),
        _ => Err(PolyfillError::parse(format!("Invalid side: {}", s), None)),
    }
}

/// Parse a raw Coinbase WebSocket message
///
/// Uses SIMD-accelerated parsing when available via simd_json,
/// falls back to serde_json for compatibility
pub fn parse_message(bytes: &mut [u8]) -> Result<Message> {
    // Try SIMD parsing first (2-3x faster)
    let value: Value = match simd_json::serde::from_slice(bytes) {
        Ok(v) => v,
        Err(_) => {
            // Fallback to serde_json
            serde_json::from_slice(bytes)
                .map_err(|e| PolyfillError::parse(format!("JSON parse error: {}", e), None))?
        },
    };

    parse_message_value(value)
}

/// Parse from a JSON Value (useful when message is already parsed)
pub fn parse_message_value(value: Value) -> Result<Message> {
    let type_str = value
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PolyfillError::parse("Missing 'type' field", None))?;

    match type_str {
        "snapshot" => {
            let snapshot: Snapshot = serde_json::from_value(value)
                .map_err(|e| PolyfillError::parse(format!("Invalid snapshot: {}", e), None))?;
            Ok(Message::Snapshot(snapshot))
        },
        "l2update" => {
            let update: L2Update = serde_json::from_value(value)
                .map_err(|e| PolyfillError::parse(format!("Invalid l2update: {}", e), None))?;
            Ok(Message::L2Update(update))
        },
        "heartbeat" => {
            let heartbeat: Heartbeat = serde_json::from_value(value)
                .map_err(|e| PolyfillError::parse(format!("Invalid heartbeat: {}", e), None))?;
            Ok(Message::Heartbeat(heartbeat))
        },
        "subscriptions" => {
            let subs: Subscriptions = serde_json::from_value(value)
                .map_err(|e| PolyfillError::parse(format!("Invalid subscriptions: {}", e), None))?;
            Ok(Message::Subscriptions(subs))
        },
        "match" | "last_match" => {
            let m: Match = serde_json::from_value(value)
                .map_err(|e| PolyfillError::parse(format!("Invalid match: {}", e), None))?;
            Ok(Message::Match(m))
        },
        "error" => {
            let err: ErrorMessage = serde_json::from_value(value)
                .map_err(|e| PolyfillError::parse(format!("Invalid error message: {}", e), None))?;
            Ok(Message::Error(err))
        },
        _ => {
            // Unknown message type - treat as heartbeat to avoid breaking
            Ok(Message::Heartbeat(Heartbeat {
                product_id: None,
                sequence: None,
                time: None,
            }))
        },
    }
}

/// Convert a Snapshot to fast internal format
///
/// Parses all price/size strings to fixed-point integers upfront
/// so orderbook operations can use pure integer math.
///
/// Note: Extreme prices (>$429k) that exceed u32 limits are silently skipped.
/// These are deep book levels irrelevant for trading (e.g., BTC asks at $500k when price is $94k).
pub fn snapshot_to_fast(snapshot: &Snapshot) -> Result<FastSnapshot> {
    fn project_side(levels: &[(String, String)]) -> Result<Vec<(Price, Qty)>> {
        let mut projected = Vec::with_capacity(levels.len());
        for (price, size) in levels {
            let (price, size) = exact_level(price, size)?;
            if let Some(level) = project_level(price, size)? {
                projected.push(level);
            }
        }
        Ok(projected)
    }

    Ok(FastSnapshot {
        bids: project_side(&snapshot.bids)?,
        asks: project_side(&snapshot.asks)?,
        product_id: snapshot.product_id.clone(),
    })
}

/// Convert an L2Update to fast internal format
///
/// Parses all changes to fixed-point integers for fast orderbook updates.
/// Extreme prices that exceed u32 limits are silently skipped.
pub fn l2update_to_fast(update: &L2Update) -> Result<FastL2Update> {
    let mut changes = Vec::with_capacity(update.changes.len());
    for (side_str, price_str, size_str) in &update.changes {
        let side = parse_side(side_str)?;
        let (price, size) = exact_level(price_str, size_str)?;
        if let Some((price, size)) = project_level(price, size)? {
            changes.push(FastDelta { side, price, size });
        }
    }

    Ok(FastL2Update {
        product_id: update.product_id.clone(),
        changes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_price() {
        // BTC price around $94,000
        let price = parse_price("94123.45").unwrap();
        assert_eq!(price, 941234500); // 94123.45 * 10000

        // Minimum tick
        let price = parse_price("0.0001").unwrap();
        assert_eq!(price, 1);

        // $1
        let price = parse_price("1.0000").unwrap();
        assert_eq!(price, 10000);
    }

    #[test]
    fn test_parse_size() {
        // 1 BTC
        let size = parse_size("1.00000000").unwrap();
        assert_eq!(size, 10000); // 1.0 * 10000

        // Small amount
        let size = parse_size("0.00010000").unwrap();
        assert_eq!(size, 1);
    }

    #[test]
    fn projection_skips_deep_asks_but_rejects_malformed_levels() {
        let mut snapshot = Snapshot {
            product_id: "BTC-USD".into(),
            bids: vec![],
            asks: vec![("500000".into(), "1".into()), ("94000".into(), "2".into())],
        };
        assert_eq!(
            snapshot_to_fast(&snapshot).unwrap().asks,
            [(940000000, 20000)]
        );
        snapshot.asks[0].1 = "bad".into();
        assert!(snapshot_to_fast(&snapshot).is_err());

        let update = L2Update {
            product_id: snapshot.product_id,
            time: "2026-01-01T00:00:00Z".into(),
            changes: vec![("bad".into(), "500000".into(), "0".into())],
        };
        assert!(l2update_to_fast(&update).is_err());
    }

    #[test]
    fn test_parse_side() {
        assert_eq!(parse_side("buy").unwrap(), Side::BUY);
        assert_eq!(parse_side("sell").unwrap(), Side::SELL);
        assert!(parse_side("invalid").is_err());
    }
}
