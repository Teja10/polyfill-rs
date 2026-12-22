//! Coinbase message decoding
//!
//! Fast parsing of Coinbase WebSocket messages using SIMD-accelerated JSON
//! parsing when available, with serde_json fallback.

use crate::coinbase::types::*;
use crate::errors::{PolyfillError, Result};
use crate::types::{decimal_to_qty, Qty, Side};
use rust_decimal::Decimal;
use serde_json::Value;

fn parse_decimal(value: &str) -> Result<Decimal> {
    Decimal::from_str_exact(value)
        .map_err(|e| PolyfillError::parse(format!("Invalid Coinbase level: {e}"), None))
}

/// Parse without rounding: a sub-tick BTC size is not a deletion.
pub(super) fn exact_level(price: &str, size: &str) -> Result<(Decimal, Decimal)> {
    let (price, size) = (parse_decimal(price)?, parse_decimal(size)?);
    if price <= Decimal::ZERO || size < Decimal::ZERO {
        return Err(PolyfillError::parse(
            "Nonpositive Coinbase price or negative size",
            None,
        ));
    }
    Ok((price, size))
}

/// Round a size to book units, rejecting quantities outside the book's range.
pub(super) fn quantity_units(size: Decimal) -> Result<Qty> {
    decimal_to_qty(size).map_err(|e| PolyfillError::parse(e, None))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_side() {
        assert_eq!(parse_side("buy").unwrap(), Side::BUY);
        assert_eq!(parse_side("sell").unwrap(), Side::SELL);
        assert!(parse_side("invalid").is_err());
    }
}
