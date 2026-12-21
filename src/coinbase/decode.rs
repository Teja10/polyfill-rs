//! Coinbase message decoding
//!
//! Fast parsing of Coinbase WebSocket messages using SIMD-accelerated JSON
//! parsing when available, with serde_json fallback.

use crate::coinbase::types::*;
use crate::errors::{PolyfillError, Result};
use crate::types::{
    decimal_to_price, decimal_to_qty, price_to_decimal, Price, Qty, Side, MAX_QTY, SCALE_FACTOR,
};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::BTreeMap;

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

// Bound individual sizes and running totals before scaling to book units.
const SIZE_CEILING: Qty = MAX_QTY / SCALE_FACTOR + 1;

fn nonnegative_size(value: &str) -> Result<Decimal> {
    let size = parse_decimal(value)?;
    if size < Decimal::ZERO || size > Decimal::from(SIZE_CEILING) {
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

/// Round a validated size to book units, rejecting quantities outside the book's range.
pub(super) fn quantity_units(size: Decimal) -> Result<Qty> {
    decimal_to_qty(size).map_err(|e| PolyfillError::parse(e, None))
}

/// Add nonnegative snapshot sizes, rejecting overflow or loss of decimal precision.
pub(super) fn add_exact_size(total: Decimal, size: Decimal) -> Result<Decimal> {
    let sum = total
        .checked_add(size)
        .filter(|&sum| sum <= Decimal::from(SIZE_CEILING))
        .ok_or_else(|| PolyfillError::parse("Coinbase quantity overflow", None))?;

    // checked_add can round to fit its 96-bit mantissa. When scale shrinks, the
    // discarded digits must sum to zero or carry exactly into the retained digits.
    let scale = total.scale().max(size.scale());
    if sum.scale() < scale {
        let discarded = |value: Decimal| {
            let digits = value.scale().saturating_sub(sum.scale());
            (value.mantissa() % 10_i128.pow(digits)) * 10_i128.pow(scale - value.scale())
        };
        let remainder = discarded(total) + discarded(size);
        if remainder != 0 && remainder != 10_i128.pow(scale - sum.scale()) {
            return Err(PolyfillError::validation(
                "Coinbase snapshot quantity loses decimal precision",
            ));
        }
    }
    Ok(sum)
}

/// Combine projected quantities without exceeding the book's arithmetic limit.
pub(super) fn add_units(total: Qty, units: Qty) -> Result<Qty> {
    // Each operand is at most MAX_QTY (half the signed integer range).
    let sum = total + units;
    if sum > MAX_QTY {
        return Err(PolyfillError::parse(
            "Coinbase tick quantity exceeds maximum",
            None,
        ));
    }
    Ok(sum)
}

/// Only out-of-range prices are omitted from the legacy four-place view.
pub(super) fn project_level(price: Decimal, size: Decimal) -> Result<Option<(Price, Qty)>> {
    let units = quantity_units(size)?;
    Ok(price_ticks(price).map(|ticks| (ticks, units)))
}

/// Return the exact four-place tick for Coinbase price `s`.
///
/// Invalid, nonpositive, off-tick or out-of-range prices return a parse error.
/// Only the stateful stream can safely aggregate distinct prices at one tick.
pub fn parse_price(s: &str) -> Result<Price> {
    let price = positive_price(s)?;
    price_ticks(price)
        .filter(|&tick| price_to_decimal(tick) == price)
        .ok_or_else(|| PolyfillError::parse("Coinbase price is not an exact book tick", None))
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
/// Sum decimal quantities at each exact tick before rounding once. Return
/// nonzero levels from `snapshot` best prices first on each side.
/// Invalid levels, prices not representable as exact ticks and totals exceeding
/// the quantity limit return a parse error. A duplicate price whose quantity
/// cannot be summed exactly returns a validation error.
pub fn snapshot_to_fast(snapshot: &Snapshot) -> Result<FastSnapshot> {
    fn project_side(levels: &[(String, String)]) -> Result<Vec<(Price, Qty)>> {
        let mut totals = BTreeMap::new();
        for (price, size) in levels {
            let total = totals.entry(parse_price(price)?).or_insert(Decimal::ZERO);
            *total = add_exact_size(*total, nonnegative_size(size)?)?;
        }

        let mut projected = Vec::with_capacity(totals.len());
        for (price, size) in totals {
            let units = quantity_units(size)?;
            if units != 0 {
                projected.push((price, units));
            }
        }
        Ok(projected)
    }

    let mut bids = project_side(&snapshot.bids)?;
    bids.reverse();
    Ok(FastSnapshot {
        bids,
        asks: project_side(&snapshot.asks)?,
        product_id: snapshot.product_id.clone(),
    })
}

/// Convert an L2Update to fast internal format
///
/// Return absolute changes in wire order. Invalid sides, invalid sizes and
/// prices not representable as exact ticks return a parse error, even for deletes.
pub fn l2update_to_fast(update: &L2Update) -> Result<FastL2Update> {
    let mut changes = Vec::with_capacity(update.changes.len());
    for (side_str, price_str, size_str) in &update.changes {
        changes.push(FastDelta {
            side: parse_side(side_str)?,
            price: parse_price(price_str)?,
            size: parse_size(size_str)?,
        });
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
    fn stateless_conversions_reject_out_of_range_prices_and_malformed_levels() {
        let mut snapshot = Snapshot {
            product_id: "BTC-USD".into(),
            bids: vec![],
            asks: vec![("500000".into(), "1".into()), ("94000".into(), "2".into())],
        };
        assert!(snapshot_to_fast(&snapshot).is_err());
        snapshot.asks[0].0 = "95000".into();
        snapshot.asks[0].1 = "bad".into();
        assert!(snapshot_to_fast(&snapshot).is_err());

        let mut update = L2Update {
            product_id: snapshot.product_id,
            time: "2026-01-01T00:00:00Z".into(),
            changes: vec![("sell".into(), "500000".into(), "0".into())],
        };
        assert!(l2update_to_fast(&update).is_err());
        update.changes[0] = ("bad".into(), "95000".into(), "0".into());
        assert!(l2update_to_fast(&update).is_err());
    }

    #[test]
    fn stateless_conversions_reject_colliding_prices_and_off_tick_deletes() {
        let snapshot = Snapshot {
            product_id: "BTC-USD".into(),
            bids: vec![
                ("0.10001".into(), "1".into()),
                ("0.10002".into(), "2".into()),
            ],
            asks: vec![],
        };
        assert!(snapshot_to_fast(&snapshot).is_err());
        let mut update = L2Update {
            product_id: snapshot.product_id,
            time: "2026-01-01T00:00:00Z".into(),
            changes: vec![("buy".into(), "0.10001".into(), "0".into())],
        };
        assert!(l2update_to_fast(&update).is_err());
        update.changes[0].1 = "0.10000".into();
        let deletion = &l2update_to_fast(&update).unwrap().changes[0];
        assert_eq!((deletion.price, deletion.size), (1000, 0));
    }

    #[test]
    fn snapshot_rounds_duplicate_sizes_once_and_omits_zero_levels() {
        let mut snapshot = Snapshot {
            product_id: "BTC-USD".into(),
            bids: vec![
                ("1".into(), "0.00004".into()),
                ("2".into(), "1".into()),
                ("1.0000".into(), "0.00004".into()),
            ],
            asks: vec![("3".into(), "0".into()), ("4".into(), "0.00004".into())],
        };
        let fast = snapshot_to_fast(&snapshot).unwrap();
        assert_eq!(fast.bids, [(20000, 10000), (10000, 1)]);
        assert!(fast.asks.is_empty());

        // Neither fragment rounds up alone, but together they exceed the limit.
        snapshot.bids.push((
            "1".into(),
            format!("{}.{:04}", MAX_QTY / SCALE_FACTOR, MAX_QTY % SCALE_FACTOR),
        ));
        assert!(snapshot_to_fast(&snapshot).is_err());
    }

    #[test]
    fn snapshot_rejects_precision_loss_but_allows_exact_carry() {
        let mut snapshot = Snapshot {
            product_id: "BTC-USD".into(),
            bids: vec![
                ("1".into(), "10".into()),
                ("1.0".into(), "0.0000500000000000000000000001".into()),
            ],
            asks: vec![],
        };
        assert!(matches!(
            snapshot_to_fast(&snapshot),
            Err(PolyfillError::Validation { .. })
        ));

        snapshot.bids[0].1 = "4.9999999999999999999999999999".into();
        snapshot.bids[1].1 = "5.0000000000000000000000000001".into();
        assert_eq!(snapshot_to_fast(&snapshot).unwrap().bids, [(10000, 100000)]);
    }

    #[test]
    fn snapshot_combines_identical_prices_and_rejects_excess_liquidity() {
        let mut snapshot = Snapshot {
            product_id: "BTC-USD".into(),
            bids: vec![("0.1".into(), "1".into()), ("0.10000".into(), "2".into())],
            asks: vec![],
        };
        assert_eq!(snapshot_to_fast(&snapshot).unwrap().bids, [(1000, 30000)]);
        snapshot.bids[0].1 = "461168601842738".into();
        snapshot.bids[1].1 = "461168601842738".into();
        assert!(snapshot_to_fast(&snapshot).is_err());
    }

    #[test]
    fn test_parse_side() {
        assert_eq!(parse_side("buy").unwrap(), Side::BUY);
        assert_eq!(parse_side("sell").unwrap(), Side::SELL);
        assert!(parse_side("invalid").is_err());
    }
}
