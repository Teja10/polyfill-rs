//! Match-time fee estimation for CLOB markets. Signed orders do not include fees.

use alloy_primitives::U256;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;

use crate::{ClobFeeDetails, PolyfillError, Result};

/// Liquidity role of the fill being priced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeeRole {
    /// Resting order providing liquidity.
    Maker,
    /// Incoming order consuming liquidity.
    Taker,
}

// Decimal::checked_mul can round even when it succeeds. Two nonnegative 96-bit
// mantissas fit in U256; discard only trailing zeros before narrowing the product.
fn exact_product(left: Decimal, right: Decimal) -> Result<Decimal> {
    let mut product =
        U256::from(left.mantissa().unsigned_abs()) * U256::from(right.mantissa().unsigned_abs());
    let mut scale = left.scale() + right.scale();
    while scale > Decimal::MAX_SCALE || product.bit_len() > 96 {
        if scale == 0 {
            return Err(PolyfillError::validation("Fee calculation overflow"));
        }
        let (quotient, remainder) = product.div_rem(U256::from(10));
        if !remainder.is_zero() {
            return Err(PolyfillError::validation(
                "Fee calculation loses decimal precision",
            ));
        }
        product = quotient;
        scale -= 1;
    }
    Ok(Decimal::from_i128_with_scale(
        product.to::<u128>() as i128,
        scale,
    ))
}

/// Estimate a fill's fee in quote currency for `shares` at unit `price`.
///
/// `schedule` comes from the market's `fd`; `role` determines maker exemption.
/// The formula is `shares * rate * (price * (1 - price))^exponent`.
/// [Fees](https://docs.polymarket.com/trading/fees) below 0.00001 are zero;
/// otherwise round once to five places, with ties rounded up.
///
/// # Errors
/// Returns a validation error for negative shares or rate, a price outside (0, 1),
/// or an intermediate product that cannot be represented exactly as a decimal.
///
/// # Examples
/// ```
/// use polyfill_rs::{calculate_fee, ClobFeeDetails, FeeRole};
/// use rust_decimal_macros::dec;
/// let schedule = ClobFeeDetails { fee_rate: dec!(0.05), fee_exponent: 1, taker_only: true };
/// let fee = calculate_fee(dec!(100), dec!(0.5), &schedule, FeeRole::Taker)?;
/// assert_eq!(fee, dec!(1.25));
/// # Ok::<(), polyfill_rs::PolyfillError>(())
/// ```
pub fn calculate_fee(
    shares: Decimal,
    price: Decimal,
    schedule: &ClobFeeDetails,
    role: FeeRole,
) -> Result<Decimal> {
    if shares < Decimal::ZERO || schedule.fee_rate < Decimal::ZERO {
        return Err(PolyfillError::validation(
            "Negative share count or fee rate",
        ));
    }
    if price <= Decimal::ZERO || price >= Decimal::ONE {
        return Err(PolyfillError::validation(
            "Price must be strictly between zero and one",
        ));
    }
    if schedule.taker_only && role == FeeRole::Maker {
        return Ok(Decimal::ZERO);
    }

    let mut fee = exact_product(shares, schedule.fee_rate)?;
    if fee < dec!(0.00001) {
        return Ok(Decimal::ZERO);
    }
    if schedule.fee_exponent != 0 {
        let base = exact_product(price, Decimal::ONE - price)?;
        // Each step reduces the fee by at least 4x, bounding even u32::MAX exponents.
        for _ in 0..schedule.fee_exponent {
            fee = exact_product(fee, base)?;
            if fee < dec!(0.00001) {
                return Ok(Decimal::ZERO);
            }
        }
    }
    Ok(fee.round_dp_with_strategy(5, RoundingStrategy::MidpointAwayFromZero))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEDULE: ClobFeeDetails = ClobFeeDetails {
        fee_rate: dec!(0.05),
        fee_exponent: 1,
        taker_only: true,
    };

    #[test]
    fn share_fees_apply_role_and_integer_exponent() {
        for (exponent, expected) in [
            (0, dec!(5)),
            (1, dec!(0.8)),
            (2, dec!(0.128)),
            (u32::MAX, dec!(0)),
        ] {
            let schedule = ClobFeeDetails {
                fee_exponent: exponent,
                taker_only: false,
                ..SCHEDULE
            };
            for role in [FeeRole::Maker, FeeRole::Taker] {
                assert_eq!(
                    calculate_fee(dec!(100), dec!(0.2), &schedule, role).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn minimum_charge_precedes_five_place_rounding() {
        for (shares, expected) in [
            (dec!(0.000799), dec!(0)),
            (dec!(0.0008), dec!(0.00001)),
            (dec!(0.000801), dec!(0.00001)),
            (dec!(0.0012), dec!(0.00002)),
        ] {
            assert_eq!(
                calculate_fee(shares, dec!(0.5), &SCHEDULE, FeeRole::Taker).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn market_value_round_trip_cannot_raise_a_fee_to_the_minimum_charge() {
        let body = include_str!("../tests/fixtures/clob_market_info_fee_enabled.json")
            .replace("0.05", "0.04999999999999999999");
        let market: crate::ClobMarketDetails = serde_json::from_str(&body).unwrap();
        let encoded = serde_json::to_string(&market).unwrap();
        assert!(encoded.contains(r#""r":0.04999999999999999999"#));
        let decoded: crate::ClobMarketDetails = serde_json::from_str(&encoded).unwrap();
        let schedule = decoded.fee_details.unwrap();

        assert_eq!(schedule.fee_rate, dec!(0.04999999999999999999));
        assert_eq!(
            calculate_fee(dec!(0.0008), dec!(0.5), &schedule, FeeRole::Taker).unwrap(),
            Decimal::ZERO
        );
    }

    #[test]
    fn inexact_price_product_cannot_round_up_to_minimum_charge() {
        assert!(calculate_fee(
            dec!(0.0008),
            dec!(0.500000000000001),
            &SCHEDULE,
            FeeRole::Taker,
        )
        .is_err());
    }

    #[test]
    fn exact_product_retains_representable_cross_factor_zeros() {
        assert_eq!(
            exact_product(dec!(0.0000000000000000000000000002), dec!(0.5)).unwrap(),
            dec!(0.0000000000000000000000000001)
        );
    }

    #[test]
    fn rejects_invalid_inputs_and_overflow() {
        for (shares, price) in [
            (dec!(-1), dec!(0.5)),
            (dec!(1), dec!(0)),
            (dec!(1), dec!(1)),
        ] {
            assert!(calculate_fee(shares, price, &SCHEDULE, FeeRole::Taker).is_err());
        }
        for fee_rate in [dec!(-1), dec!(2)] {
            let schedule = ClobFeeDetails {
                fee_rate,
                ..SCHEDULE
            };
            assert!(calculate_fee(Decimal::MAX, dec!(0.5), &schedule, FeeRole::Taker).is_err());
        }
    }
}
