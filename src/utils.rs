//! Utility functions for the Polymarket client
//!
//! This module contains optimized utility functions for performance-critical
//! operations in trading environments.

use crate::errors::{PolyfillError, Result};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use std::time::{SystemTime, UNIX_EPOCH};

/// High-precision timestamp utilities
pub mod time {
    use super::*;

    /// Get current Unix timestamp in seconds
    #[inline]
    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_secs()
    }

    /// Get current Unix timestamp in milliseconds
    #[inline]
    pub fn now_millis() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64
    }

    /// Get current Unix timestamp in microseconds
    #[inline]
    pub fn now_micros() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_micros() as u64
    }

    /// Get current Unix timestamp in nanoseconds
    #[inline]
    pub fn now_nanos() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_nanos()
    }

    /// Convert DateTime to Unix timestamp in seconds
    #[inline]
    pub fn datetime_to_secs(dt: DateTime<Utc>) -> u64 {
        dt.timestamp() as u64
    }

    /// Convert Unix timestamp to DateTime
    #[inline]
    pub fn secs_to_datetime(timestamp: u64) -> DateTime<Utc> {
        DateTime::from_timestamp(timestamp as i64, 0).unwrap_or_else(Utc::now)
    }
}

/// Price and size calculation utilities
pub mod math {
    use super::*;
    use crate::types::{Price, Qty, SCALE_FACTOR};
    use rust_decimal::prelude::*;

    // ========================================================================
    // HIGH-PERFORMANCE FIXED-POINT FUNCTIONS
    // ========================================================================
    //
    // These functions operate on our internal Price/Qty types and are
    // optimized for maximum performance. They avoid all Decimal operations.
    //
    // Performance comparison (approximate):
    // - Decimal operations: 20-100ns
    // - Fixed-point operations: 1-5ns
    //
    // That's a 10-50x speedup on the critical path!

    /// Round price to tick size (FAST VERSION)
    ///
    /// Uses only integer division and multiplication.
    ///
    /// Example: round_to_tick_fast(6543, 10) = 6540 (rounds to nearest 10 ticks)
    #[inline]
    pub fn round_to_tick_fast(price_ticks: Price, tick_size_ticks: Price) -> Price {
        if tick_size_ticks == 0 {
            return price_ticks;
        }
        // Integer division automatically truncates, then multiply back
        // For proper rounding, we add half the tick size before dividing
        let half_tick = tick_size_ticks / 2;
        ((price_ticks + half_tick) / tick_size_ticks) * tick_size_ticks
    }

    /// Calculate notional value (price * size) (FAST VERSION)
    ///
    /// Returns the result in the same scale as our quantities.
    /// This avoids the expensive Decimal multiplication.
    ///
    /// Example: notional_fast(6543, 1000000) = 6543000000 (representing $654.30)
    #[inline]
    pub fn notional_fast(price_ticks: Price, size_units: Qty) -> i64 {
        // Convert price to i64 to avoid overflow
        let price_i64 = price_ticks as i64;
        // Multiply and scale appropriately
        // Both price and size are scaled by SCALE_FACTOR, so result is scaled by SCALE_FACTOR^2
        // We divide by SCALE_FACTOR to get back to normal scale
        (price_i64 * size_units) / SCALE_FACTOR
    }

    /// Calculate spread as percentage (FAST VERSION)
    ///
    /// Returns the spread as a percentage in basis points (1/100th of a percent).
    /// This avoids floating-point arithmetic entirely.
    ///
    /// Example: spread_pct_fast(6500, 6700) = Some(307) (representing 3.07%)
    #[inline]
    pub fn spread_pct_fast(bid_ticks: Price, ask_ticks: Price) -> Option<u32> {
        if bid_ticks == 0 || ask_ticks <= bid_ticks {
            return None;
        }

        let spread = ask_ticks - bid_ticks;
        // Calculate percentage in basis points (multiply by 10000 for 4 decimal places)
        // We use u64 for intermediate calculation to avoid overflow
        let spread_bps = ((spread as u64) * 10000) / (bid_ticks as u64);

        // Convert back to u32 (should always fit since spreads are typically small)
        Some(spread_bps as u32)
    }

    /// Calculate mid price (FAST VERSION)
    ///
    /// Returns the midpoint between bid and ask in ticks.
    ///
    /// Example: mid_price_fast(6500, 6700) = Some(6600)
    #[inline]
    pub fn mid_price_fast(bid_ticks: Price, ask_ticks: Price) -> Option<Price> {
        if bid_ticks == 0 || ask_ticks == 0 || ask_ticks <= bid_ticks {
            return None;
        }

        // Use u64 to avoid overflow in addition
        let sum = (bid_ticks as u64) + (ask_ticks as u64);
        Some((sum / 2) as Price)
    }

    /// Calculate spread in ticks (FAST VERSION)
    ///
    /// Simple subtraction - much faster than Decimal operations.
    ///
    /// Example: spread_fast(6500, 6700) = Some(200) (representing $0.02 spread)
    #[inline]
    pub fn spread_fast(bid_ticks: Price, ask_ticks: Price) -> Option<Price> {
        if ask_ticks <= bid_ticks {
            return None;
        }
        Some(ask_ticks - bid_ticks)
    }

    /// Check if price is within valid range (FAST VERSION)
    ///
    /// Much faster than converting to Decimal and back.
    ///
    /// Example: is_valid_price_fast(6543, 1, 10000) = true
    #[inline]
    pub fn is_valid_price_fast(price_ticks: Price, min_tick: Price, max_tick: Price) -> bool {
        price_ticks >= min_tick && price_ticks <= max_tick
    }

    /// Convert decimal to token units (6 decimal places)
    #[inline]
    pub fn decimal_to_token_units(amount: Decimal) -> u64 {
        let scaled = amount * Decimal::from(1_000_000);
        scaled.to_u64().unwrap_or(0)
    }

    /// Convert token units back to decimal
    #[inline]
    pub fn token_units_to_decimal(units: u64) -> Decimal {
        Decimal::from(units) / Decimal::from(1_000_000)
    }

    /// Check if price is within valid range [tick_size, 1-tick_size]
    #[inline]
    pub fn is_valid_price(price: Decimal, tick_size: Decimal) -> bool {
        price >= tick_size && price <= (Decimal::ONE - tick_size)
    }

    /// Calculate maximum slippage for market order
    pub fn calculate_slippage(
        target_price: Decimal,
        executed_price: Decimal,
        side: crate::types::Side,
    ) -> Decimal {
        match side {
            crate::types::Side::BUY => {
                if executed_price > target_price {
                    (executed_price - target_price) / target_price
                } else {
                    Decimal::ZERO
                }
            },
            crate::types::Side::SELL => {
                if executed_price < target_price {
                    (target_price - executed_price) / target_price
                } else {
                    Decimal::ZERO
                }
            },
        }
    }
}

/// Network and retry utilities
pub mod retry {
    use super::*;
    use std::future::Future;
    use tokio::time::{sleep_until, Duration, Instant};

    /// Exponential backoff configuration
    #[derive(Debug, Clone)]
    pub struct RetryConfig {
        pub max_attempts: usize,
        pub initial_delay: Duration,
        pub max_delay: Duration,
        pub backoff_factor: f64,
        pub jitter: bool,
    }

    impl Default for RetryConfig {
        fn default() -> Self {
            Self {
                max_attempts: 3,
                initial_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(10),
                backoff_factor: 2.0,
                jitter: true,
            }
        }
    }

    /// Whether replaying an operation after an ambiguous failure is safe.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum OperationSafety {
        /// A transient failure may be retried.
        ReadOnly,
        /// A failed response does not prove the write failed. Never replay it.
        Write,
    }

    fn retry_wait(config: &RetryConfig, delay: Duration, hint: Duration) -> Option<Duration> {
        if hint > config.max_delay {
            return None;
        }
        let backoff = if config.jitter {
            let jitter = 0.95 + rand::random::<f64>() * 0.1;
            Duration::from_nanos((delay.as_nanos() as f64 * jitter) as u64)
        } else {
            delay
        };
        Some(backoff.min(config.max_delay).max(hint))
    }

    /// Run `operation` under `config`, allowing retries only for `ReadOnly` safety.
    ///
    /// Returns the first success or the last error if replay is unsafe, the error is
    /// permanent, attempts are exhausted, or the suggested wait exceeds `max_delay`.
    /// Zero attempts returns a configuration error without running the operation.
    pub async fn with_retry<F, Fut, T>(
        config: &RetryConfig,
        safety: OperationSafety,
        mut operation: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if config.max_attempts == 0 {
            return Err(PolyfillError::config("max_attempts must be positive"));
        }
        if safety == OperationSafety::Write {
            return operation().await;
        }

        let mut delay = config.initial_delay.min(config.max_delay);
        for _ in 1..config.max_attempts {
            let err = match operation().await {
                Err(err) if err.is_retryable() => err,
                result => return result,
            };
            let hint = match &err {
                PolyfillError::Api { retry_after, .. } => *retry_after,
                _ => None,
            };
            let Some(deadline) = retry_wait(config, delay, hint.unwrap_or_default())
                .and_then(|wait| Instant::now().checked_add(wait))
            else {
                return Err(err);
            };
            sleep_until(deadline).await;
            delay = Duration::from_nanos((delay.as_nanos() as f64 * config.backoff_factor) as u64)
                .min(config.max_delay);
        }
        operation().await
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn server_delay_is_a_floor_not_a_replacement_for_backoff() {
            let config = RetryConfig {
                jitter: false,
                ..RetryConfig::default()
            };
            let short = Duration::from_secs(1);
            let long = Duration::from_secs(3);
            assert_eq!(retry_wait(&config, short, long), Some(long));
            assert_eq!(retry_wait(&config, long, short), Some(long));
        }

        #[tokio::test]
        async fn transient_errors_only_replay_reads() {
            let config = RetryConfig {
                initial_delay: Duration::ZERO,
                jitter: false,
                ..RetryConfig::default()
            };
            for status in [425, 503] {
                for safety in [OperationSafety::ReadOnly, OperationSafety::Write] {
                    let mut calls = 0;
                    let result = with_retry(&config, safety, || {
                        calls += 1;
                        std::future::ready(if calls == 1 {
                            Err(PolyfillError::api(status, "transient"))
                        } else {
                            Ok(())
                        })
                    })
                    .await;
                    match safety {
                        OperationSafety::ReadOnly => {
                            result.unwrap();
                            assert_eq!(calls, 2);
                        },
                        OperationSafety::Write => {
                            assert!(
                                matches!(result, Err(PolyfillError::Api { status: actual, .. }) if actual == status)
                            );
                            assert_eq!(calls, 1);
                        },
                    }
                }
            }
        }

        #[tokio::test]
        async fn excessive_hints_return_the_original_error_without_replay() {
            let config = RetryConfig {
                max_delay: Duration::ZERO,
                ..RetryConfig::default()
            };
            for hint in [Duration::from_secs(1), Duration::MAX] {
                let mut calls = 0;
                let result = with_retry(&config, OperationSafety::ReadOnly, || {
                    calls += 1;
                    std::future::ready(Err::<(), _>(PolyfillError::Api {
                        status: 503,
                        message: "unavailable".into(),
                        retry_after: Some(hint),
                    }))
                })
                .await;
                assert_eq!(calls, 1);
                assert!(
                    matches!(result, Err(PolyfillError::Api { retry_after: Some(value), .. }) if value == hint)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn test_token_units_conversion() {
        use math::{decimal_to_token_units, token_units_to_decimal};

        let amount = Decimal::from_str("1.234567").unwrap();
        let units = decimal_to_token_units(amount);
        assert_eq!(units, 1_234_567);

        let back = token_units_to_decimal(units);
        assert_eq!(back, amount);
    }
}
