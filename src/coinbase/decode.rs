//! Typed decoding of Coinbase WebSocket messages.

use crate::coinbase::types::{Heartbeat, Message};
use crate::errors::{PolyfillError, Result};
use crate::types::{decimal_to_qty, Qty, Side};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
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

/// Return the type of a raw message if [`parse_message_value`] decodes it. The result is never
/// the peer's own text, so it is safe to log.
pub(super) fn known_type(value: &Value) -> Option<&'static str> {
    const TYPES: [&str; 7] = [
        "l2update",
        "match",
        "heartbeat",
        "snapshot",
        "subscriptions",
        "last_match",
        "error",
    ];
    let name = value.get("type")?.as_str()?;
    TYPES.into_iter().find(|known| *known == name)
}

fn decode<T: DeserializeOwned>(name: &str, value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|e| PolyfillError::parse(format!("Invalid {name}: {e}"), None))
}

/// Decode a raw Coinbase WebSocket message. An unknown type decodes as an empty heartbeat.
pub fn parse_message_value(value: Value) -> Result<Message> {
    let type_str = value
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PolyfillError::parse("Missing 'type' field", None))?;

    match type_str {
        "snapshot" => decode("snapshot", value).map(Message::Snapshot),
        "l2update" => decode("l2update", value).map(Message::L2Update),
        "heartbeat" => decode("heartbeat", value).map(Message::Heartbeat),
        "subscriptions" => decode("subscriptions", value).map(Message::Subscriptions),
        "match" | "last_match" => decode("match", value).map(Message::Match),
        "error" => decode("error message", value).map(Message::Error),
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
