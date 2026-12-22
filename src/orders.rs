//! Order creation and signing functionality
//!
//! This module handles the complex process of creating and signing orders
//! for the Polymarket CLOB, including EIP-712 signature generation.

use crate::auth::sign_order_message;
use crate::client::OrderArgs;
use crate::errors::{PolyfillError, Result};
use crate::types::{MarketOrderArgs, OrderRules, Route, Side, SignedOrder};
use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{eip712_domain, Eip712Domain};
use rust_decimal::Decimal;

/// Funding account. Smart wallet variants require a nonzero address distinct from the key.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Wallet {
    /// The signing key holds funds directly.
    Eoa,
    /// Legacy Polymarket proxy.
    Proxy(Address),
    /// Gnosis Safe.
    Safe(Address),
    /// Deposit wallet with an owner-signed nested order.
    Deposit(Address),
}

impl Wallet {
    /// Decode an explicit signature type and maker, rejecting unknown types or signer conflicts.
    pub fn from_parts(signature_type: u8, maker: Address, signer: Address) -> Result<Self> {
        let wallet = match signature_type {
            0 if maker == signer => Self::Eoa,
            1 => Self::Proxy(maker),
            2 => Self::Safe(maker),
            3 => Self::Deposit(maker),
            _ => return Err(PolyfillError::config("Invalid wallet type or EOA maker")),
        };
        wallet.validate(signer)?;
        Ok(wallet)
    }

    fn validate(self, signer: Address) -> Result<()> {
        let maker = self.maker(signer);
        if signer.is_zero() || maker.is_zero() || (self != Self::Eoa && maker == signer) {
            return Err(PolyfillError::config(
                "Invalid wallet and account signer pairing",
            ));
        }
        Ok(())
    }

    fn maker(self, signer: Address) -> Address {
        match self {
            Self::Eoa => signer,
            Self::Proxy(address) | Self::Safe(address) | Self::Deposit(address) => address,
        }
    }

    pub(crate) fn order_signer(self, owner: Address) -> Address {
        match self {
            Self::Deposit(address) => address,
            Self::Eoa | Self::Proxy(_) | Self::Safe(_) => owner,
        }
    }

    /// Return the CLOB signature code for this funding account.
    pub fn signature_type(self) -> u8 {
        match self {
            Self::Eoa => 0,
            Self::Proxy(_) => 1,
            Self::Safe(_) => 2,
            Self::Deposit(_) => 3,
        }
    }
}

/// Trading approvals granted by `owner` on `ledger` to each applicable spender/operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradingApproval {
    /// Account holding the collateral or outcome tokens.
    pub owner: Address,
    /// ERC-20 for buys, ERC-1155 for sells.
    pub ledger: &'static str,
    /// Exchange spender or operator.
    pub exchange: &'static str,
    /// Additional spender or operator required on the negative-risk CTF route.
    pub adapter: Option<&'static str>,
}

/// Validated six-decimal units. Only market buys target cash instead of shares.
struct OrderAmounts {
    maker: u64,
    taker: u64,
    market_buy: bool,
}

/// Polygon, the only chain Polymarket settles on.
pub(crate) const POLYGON_CHAIN_ID: u64 = 137;

pub const EXCHANGE_V2: &str = "0xE111180000d2663C0091e4f400237545B87B996B";
pub const NEG_RISK_EXCHANGE_V2: &str = "0xe2222d279d744050d28e00520010520000310F59";
pub const NEG_RISK_ADAPTER: &str = "0xd91E80cF2E7be2e162c6513ceD06f1dD0dA35296";
pub const COLLATERAL_PUSD: &str = "0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB";
pub const CONDITIONAL_TOKENS: &str = "0x4D97DCd97eC945f40cF65F87097ACe5EA0476045";
pub const COLLATERAL_ONRAMP: &str = "0x93070a847efEf7F70739046A929D47a521F5B8ee";

/// Order builder for creating and signing orders
pub struct OrderBuilder {
    signer: PrivateKeySigner,
    wallet: Wallet,
}

/// Prices are always representable in ten-thousandths. The second result is
/// the smallest allowed market-buy share increment in millionths of a share.
fn price_grid(price: Decimal, tick: Decimal) -> Result<(u64, u64)> {
    let tick_units = scaled_units(tick, 4)?;
    let quantum = match tick_units {
        1000 | 100 | 10 | 1 => tick_units,
        50 => 10,
        25 => 1,
        _ => {
            return Err(PolyfillError::validation(format!(
                "Unsupported tick size: {tick}"
            )))
        },
    };
    let units = scaled_units(price, 4)?;
    if units >= 10_000 || units % tick_units != 0 {
        return Err(PolyfillError::validation(format!(
            "Price {price} is off grid for tick {tick}"
        )));
    }
    Ok((units, quantum))
}

fn amount_overflow() -> PolyfillError {
    PolyfillError::validation("Order amount exceeds supported range")
}

fn scaled_units(value: Decimal, decimals: u32) -> Result<u64> {
    let value = value.normalize();
    if value <= Decimal::ZERO || value.scale() > decimals {
        return Err(PolyfillError::validation(format!(
            "Expected positive value with at most {decimals} decimals, got {value}"
        )));
    }
    u64::try_from(value.mantissa())
        .ok()
        .and_then(|n| n.checked_mul(10_u64.pow(decimals - value.scale())))
        .ok_or_else(amount_overflow)
}

fn input_units(value: Decimal, minimum: Decimal, unit: &str) -> Result<u64> {
    if minimum <= Decimal::ZERO {
        return Err(PolyfillError::validation(format!(
            "Minimum in {unit} must be positive"
        )));
    }
    if value < minimum {
        return Err(PolyfillError::validation(format!(
            "Order below minimum {minimum} {unit}"
        )));
    }
    scaled_units(value, 2)?
        .checked_mul(10_000)
        .ok_or_else(amount_overflow)
}

impl OrderAmounts {
    fn limit(args: &OrderArgs, rules: &OrderRules) -> Result<Self> {
        let (price, _) = price_grid(args.price, rules.tick_size)?;
        let shares = input_units(args.size, rules.minimum_order_size, "shares")?;
        // Shares are multiples of 10_000 and price is below 10_000, so this is exact
        // and the result cannot exceed shares.
        let cash = (shares / 10_000) * price;
        let (maker, taker) = match args.side {
            Side::BUY => (cash, shares),
            Side::SELL => (shares, cash),
        };
        Ok(Self {
            maker,
            taker,
            market_buy: false,
        })
    }

    fn market_buy(args: &MarketOrderArgs, price: Decimal, tick: Decimal) -> Result<Self> {
        let (price, quantum) = price_grid(price, tick)?;
        let cash = input_units(args.amount, args.minimum_market_buy_cash, "USD")?;
        // Widen before scaling; integer division floors only the derived share count.
        let numerator = u128::from(cash) * 10_000;
        let shares = u64::try_from(numerator / u128::from(price)).map_err(|_| amount_overflow())?;
        let shares = shares - shares % quantum;
        if numerator >= u128::from(shares) * u128::from(price + 1) {
            return Err(PolyfillError::validation(
                "Market buy rounding crosses the next price increment",
            ));
        }
        Ok(Self {
            maker: cash,
            taker: shares,
            market_buy: true,
        })
    }
}

/// Return the EIP-712 domain that signs orders for `route`.
pub(crate) fn order_eip712_domain(route: Route) -> Eip712Domain {
    let (exchange, version) = exchange_route(route);
    let address: Address = exchange
        .parse()
        .expect("Exchange constants are valid addresses");
    eip712_domain!(
        name: "Polymarket CTF Exchange",
        version: version,
        chain_id: POLYGON_CHAIN_ID,
        verifying_contract: address,
    )
}

/// Return the exchange address and its signing domain version.
fn exchange_route(route: Route) -> (&'static str, &'static str) {
    match route {
        Route::Ctf { neg_risk: false } => (EXCHANGE_V2, "2"),
        Route::Ctf { neg_risk: true } => (NEG_RISK_EXCHANGE_V2, "2"),
        Route::V2 => ("0xe3333700cA9d93003F00f0F71f8515005F6c00Aa", "3"),
    }
}

/// Generate a random order salt below the current Unix second.
fn generate_seed(now_ms: u64) -> u64 {
    ((now_ms / 1000) as f64 * rand::random::<f64>()) as u64
}

impl OrderBuilder {
    /// Bind a key to its funding account, rejecting invalid smart wallet addresses.
    pub fn new(signer: PrivateKeySigner, wallet: Wallet) -> Result<Self> {
        wallet.validate(signer.address())?;
        Ok(Self { signer, wallet })
    }

    pub(crate) fn signer(&self) -> &PrivateKeySigner {
        &self.signer
    }

    /// Return the validated funding account.
    pub fn wallet(&self) -> Wallet {
        self.wallet
    }

    /// Return the approvals the funding account needs to trade `side` on `route`.
    pub fn trading_approval(&self, side: Side, route: Route) -> TradingApproval {
        let ledger = match (side, route) {
            (Side::BUY, _) => COLLATERAL_PUSD,
            (Side::SELL, Route::Ctf { .. }) => CONDITIONAL_TOKENS,
            (Side::SELL, Route::V2) => "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF",
        };
        TradingApproval {
            owner: self.wallet.maker(self.signer.address()),
            ledger,
            exchange: exchange_route(route).0,
            adapter: (route == Route::Ctf { neg_risk: true }).then_some(NEG_RISK_ADAPTER),
        }
    }

    /// Walk `positions` best-first and return the marginal ask for `amount_to_match` USD.
    /// Spend must fit in a positive `u64` count of millionths of a dollar.
    /// Ask prices support four decimal places and share sizes six, ignoring trailing zeros.
    ///
    /// # Errors
    /// Returns a validation error for unsupported spend, invalid asks or arithmetic overflow,
    /// or `OrderErrorKind::InsufficientLiquidity` if the book cannot cover the spend.
    pub fn calculate_market_price(
        &self,
        positions: &[crate::types::OrderSummary],
        amount_to_match: Decimal,
    ) -> Result<Decimal> {
        scaled_units(amount_to_match, 6)?;

        // Any cost or sum below the spend has at most 14 integer and 10 fractional
        // digits, so Decimal represents it exactly. Larger values already fill the order.
        let mut sum = Decimal::ZERO;
        for level in positions {
            let price = level.price.normalize();
            let size = level.size.normalize();
            if price <= Decimal::ZERO
                || price >= Decimal::ONE
                || price.scale() > 4
                || size <= Decimal::ZERO
                || size.scale() > 6
            {
                return Err(PolyfillError::validation("Invalid ask level"));
            }
            sum = size
                .checked_mul(price)
                .and_then(|cost| sum.checked_add(cost))
                .ok_or_else(amount_overflow)?;
            if sum >= amount_to_match {
                return Ok(level.price);
            }
        }

        Err(PolyfillError::order(
            format!(
                "Not enough liquidity to create market order with amount {}",
                amount_to_match
            ),
            crate::errors::OrderErrorKind::InsufficientLiquidity,
        ))
    }

    /// Sign a market BUY at `price` under `rules`, timestamped `now_ms` (Unix milliseconds).
    ///
    /// # Errors
    ///
    /// Returns a validation error for a malformed token ID or an amount, price or ceiling
    /// outside the rules, including shares that round to a price above the ceiling.
    pub fn create_market_order(
        &self,
        order_args: &MarketOrderArgs,
        price: Decimal,
        rules: &OrderRules,
        now_ms: u64,
    ) -> Result<SignedOrder> {
        let amounts = OrderAmounts::market_buy(order_args, price, rules.tick_size)?;
        let cap = order_args.max_price;
        if cap <= Decimal::ZERO || cap >= Decimal::ONE {
            return Err(PolyfillError::validation(
                "Market buy ceiling must be between 0 and 1",
            ));
        }
        // A 64-bit amount times a 28-place decimal can exceed u128. Compare exactly
        // after flooring shares, without rounding the effective price to a Decimal.
        if U256::from(amounts.maker) * U256::from(10_u128.pow(cap.scale()))
            > U256::from(amounts.taker) * U256::from(cap.mantissa().unsigned_abs())
        {
            return Err(PolyfillError::validation(
                "Market buy exceeds maximum price",
            ));
        }

        self.build_signed_order(
            &order_args.token_id,
            Side::BUY,
            rules,
            amounts,
            generate_seed(now_ms),
            now_ms,
        )
    }

    /// Sign a limit order under `rules`, timestamped `now_ms` (Unix milliseconds).
    ///
    /// # Errors
    ///
    /// Returns a validation error for a malformed token ID, an off-grid price, or a size below
    /// the minimum or finer than 0.01 shares.
    pub fn create_order(
        &self,
        order_args: &OrderArgs,
        rules: &OrderRules,
        now_ms: u64,
    ) -> Result<SignedOrder> {
        self.build_signed_order(
            &order_args.token_id,
            order_args.side,
            rules,
            OrderAmounts::limit(order_args, rules)?,
            generate_seed(now_ms),
            now_ms,
        )
    }

    fn build_signed_order(
        &self,
        token_id: &str,
        side: Side,
        rules: &OrderRules,
        amounts: OrderAmounts,
        salt: u64,
        now_ms: u64,
    ) -> Result<SignedOrder> {
        let u256_token_id = U256::from_str_radix(token_id, 10)
            .map_err(|e| PolyfillError::validation(format!("Incorrect tokenId format: {}", e)))?;

        let order = crate::auth::Order {
            salt: U256::from(salt),
            maker: self.wallet.maker(self.signer.address()),
            signer: self.wallet.order_signer(self.signer.address()),
            tokenId: u256_token_id,
            makerAmount: U256::from(amounts.maker),
            takerAmount: U256::from(amounts.taker),
            side: side as u8,
            signatureType: self.wallet.signature_type(),
            timestamp: U256::from(now_ms),
            metadata: B256::ZERO,
            builder: rules.builder,
        };

        let (id, signature) = sign_order_message(&self.signer, &order, rules.route)?;

        Ok(SignedOrder {
            id,
            market_buy: amounts.market_buy,
            salt,
            maker: order.maker.to_checksum(None),
            signer: order.signer.to_checksum(None),
            token_id: token_id.to_owned(),
            maker_amount: amounts.maker.to_string(),
            taker_amount: amounts.taker.to_string(),
            side,
            signature_type: order.signatureType,
            timestamp: now_ms.to_string(),
            metadata: order.metadata.to_string(),
            builder: order.builder.to_string(),
            signature,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    const NOW_MS: u64 = 1_777_000_000_123;

    fn rules(tick_size: Decimal) -> OrderRules {
        OrderRules {
            route: Route::V2,
            tick_size,
            minimum_order_size: dec!(5),
            builder: B256::ZERO,
        }
    }

    fn market_args(amount: Decimal, max_price: Decimal) -> MarketOrderArgs {
        MarketOrderArgs {
            token_id: "123".into(),
            amount,
            max_price,
            minimum_market_buy_cash: dec!(1),
        }
    }

    #[test]
    fn limit_grid_and_exact_signed_ratios() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        for tick in [
            dec!(0.1),
            dec!(0.01),
            dec!(0.005),
            dec!(0.0025),
            dec!(0.001),
            dec!(0.0001),
        ] {
            for price in [tick, Decimal::ONE - tick] {
                let args = OrderArgs::new("123", price, dec!(5), Side::BUY);
                assert!(OrderAmounts::limit(&args, &rules(tick)).is_ok());
            }
        }
        let grid = rules(dec!(0.0025));
        for side in [Side::BUY, Side::SELL] {
            let mut args = OrderArgs::new("123", dec!(0.5025), dec!(10.12), side);
            let signed = builder.create_order(&args, &grid, NOW_MS).unwrap();
            let (cash, shares) = match side {
                Side::BUY => (signed.maker_amount, signed.taker_amount),
                Side::SELL => (signed.taker_amount, signed.maker_amount),
            };
            assert_eq!(cash, "5085300");
            assert_eq!(shares, "10120000");
            assert!(builder
                .create_order(&args, &rules(dec!(0.005)), NOW_MS)
                .is_err());
            for size in [
                dec!(10.123),
                dec!(4.99),
                Decimal::ZERO,
                Decimal::MAX,
                Decimal::MIN,
            ] {
                args.size = size;
                assert!(builder.create_order(&args, &grid, NOW_MS).is_err());
            }
        }
        let mut args = OrderArgs::new("123", dec!(0.5), dec!(10000), Side::BUY);
        let signed = builder.create_order(&args, &grid, NOW_MS).unwrap();
        assert_eq!(signed.maker_amount, "5000000000");
        assert_eq!(signed.taker_amount, "10000000000");
        for price in [Decimal::ZERO, Decimal::ONE, Decimal::MAX, dec!(0.50251)] {
            args.price = price;
            assert!(OrderAmounts::limit(&args, &grid).is_err());
        }
    }

    #[test]
    fn limit_cash_preserves_six_decimal_units() {
        let mut grid = rules(dec!(0.0001));
        grid.minimum_order_size = dec!(0.01);
        for (price, size, cash) in [
            (dec!(0.0001), dec!(0.01), 1),
            (dec!(0.5), dec!(3), 1_500_000),
            (dec!(0.5), dec!(2000), 1_000_000_000),
        ] {
            let args = OrderArgs::new("123", price, size, Side::BUY);
            assert_eq!(OrderAmounts::limit(&args, &grid).unwrap().maker, cash);
        }
    }

    #[test]
    fn market_price_distinguishes_exact_fill_from_insufficient_depth() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let asks = [
            crate::types::OrderSummary {
                price: dec!(0.4),
                size: dec!(2),
            },
            crate::types::OrderSummary {
                price: dec!(0.5),
                size: dec!(1),
            },
        ];
        assert_eq!(
            builder.calculate_market_price(&asks, dec!(1.30)).unwrap(),
            dec!(0.5)
        );
        for book in [&asks[..0], &asks[..]] {
            let error = builder
                .calculate_market_price(book, dec!(1.31))
                .unwrap_err();
            assert!(matches!(
                error,
                PolyfillError::Order {
                    kind: crate::errors::OrderErrorKind::InsufficientLiquidity,
                    ..
                }
            ));
        }
    }

    #[test]
    fn market_price_rejects_invalid_spend_and_asks_before_matching() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        for amount in [
            Decimal::ZERO,
            dec!(-1),
            dec!(0.0000001),
            dec!(18446744073709.551616),
        ] {
            assert!(matches!(
                builder.calculate_market_price(&[], amount),
                Err(PolyfillError::Validation { .. })
            ));
        }
        for price in [dec!(-0.01), Decimal::ZERO, Decimal::ONE, dec!(1.01)] {
            let ask = crate::types::OrderSummary {
                price,
                size: dec!(2),
            };
            assert!(matches!(
                builder.calculate_market_price(&[ask], dec!(1)),
                Err(PolyfillError::Validation { .. })
            ));
        }
    }

    #[test]
    fn market_price_rejects_oversized_spend_even_when_ask_cost_rounds_up() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        for (price, size, spend) in [
            (
                dec!(0.9),
                dec!(40000000000000000000000000001),
                dec!(36000000000000000000000000001),
            ),
            (dec!(0.5), Decimal::MAX, dec!(39614081257132168796771975168)),
        ] {
            let asks = [crate::types::OrderSummary { price, size }];
            assert!(matches!(
                builder.calculate_market_price(&asks, spend),
                Err(PolyfillError::Validation { .. })
            ));
            let max_spend = Decimal::from_i128_with_scale(i128::from(u64::MAX), 6);
            assert_eq!(
                builder.calculate_market_price(&asks, max_spend).unwrap(),
                price
            );
        }
    }

    #[test]
    fn market_price_does_not_round_up_ask_depth() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let ask = |price, size| crate::types::OrderSummary { price, size };
        for invalid in [
            ask(dec!(0.25), dec!(3.9999999999999999999999999999)),
            ask(dec!(0.25), dec!(4.0000001)),
            ask(dec!(0.25001), dec!(4)),
        ] {
            assert!(matches!(
                builder.calculate_market_price(&[invalid], dec!(1)),
                Err(PolyfillError::Validation { .. })
            ));
        }

        // The first two asks total $0.9999999998, so a $1 buy needs the third.
        let asks = [
            ask(dec!(0.49990), dec!(1.0000010)),
            ask(dec!(0.5001), dec!(0.999999)),
            ask(dec!(0.5002), dec!(0.000001)),
        ];
        assert_eq!(
            builder.calculate_market_price(&asks, dec!(1)).unwrap(),
            dec!(0.5002)
        );
    }

    #[test]
    fn market_buy_floors_derived_shares_not_spend() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let grid = rules(dec!(0.01));
        let mut args = market_args(dec!(1.01), dec!(0.52001));
        let signed = builder
            .create_market_order(&args, dec!(0.52), &grid, NOW_MS)
            .unwrap();
        assert_eq!(signed.maker_amount, "1010000");
        assert_eq!(signed.taker_amount, "1942300");
        for amount in [dec!(1.011), dec!(0.99), Decimal::MAX, Decimal::MIN] {
            args.amount = amount;
            assert!(builder
                .create_market_order(&args, dec!(0.52), &grid, NOW_MS)
                .is_err());
        }
        let shares = |amount, price, tick| {
            OrderAmounts::market_buy(&market_args(amount, price), price, tick)
                .map(|amounts| amounts.taker)
        };
        for (tick, price, expected) in [
            (dec!(0.01), dec!(0.52), 19_230_700),
            (dec!(0.005), dec!(0.505), 19_801_980),
            (dec!(0.0025), dec!(0.5025), 19_900_497),
        ] {
            assert_eq!(shares(dec!(10), price, tick).unwrap(), expected);
        }
        assert!(shares(dec!(1.01), dec!(0.9), dec!(0.1)).is_err());
        assert!(shares(dec!(10000000000), dec!(0.0001), dec!(0.0001)).is_err());
    }

    #[test]
    fn market_buy_bounds_signed_price_at_full_decimal_precision() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let grid = rules(dec!(0.01));
        let buy = |price, max_price| {
            let args = market_args(dec!(1.01), max_price);
            builder.create_market_order(&args, price, &grid, NOW_MS)
        };
        assert!(buy(dec!(0.50), dec!(0.50)).is_ok());
        for cap in [
            dec!(-1),
            Decimal::ZERO,
            Decimal::ONE,
            Decimal::MAX,
            dec!(0.52),
            dec!(0.5200020594140966894918395716),
        ] {
            assert!(buy(dec!(0.52), cap).is_err());
        }
        assert!(buy(dec!(0.52), dec!(0.5200020594140966894918395717)).is_ok());
    }

    #[test]
    fn applicable_minimum_must_be_positive() {
        let mut grid = rules(dec!(0.01));
        let limit = OrderArgs::new("123", dec!(0.5), dec!(10), Side::BUY);
        let mut market = market_args(dec!(100), limit.price);
        assert!(OrderAmounts::limit(&limit, &grid).is_ok());
        assert!(OrderAmounts::market_buy(&market, limit.price, grid.tick_size).is_ok());
        grid.minimum_order_size = Decimal::ZERO;
        market.minimum_market_buy_cash = Decimal::ZERO;
        assert!(OrderAmounts::limit(&limit, &grid).is_err());
        assert!(OrderAmounts::market_buy(&market, limit.price, grid.tick_size).is_err());
    }

    #[test]
    fn test_generate_seed() {
        let seed1 = generate_seed(NOW_MS);
        let seed2 = generate_seed(NOW_MS);
        assert_ne!(seed1, seed2);
    }

    #[test]
    fn contract_addresses_are_pinned() {
        assert_eq!(EXCHANGE_V2, "0xE111180000d2663C0091e4f400237545B87B996B");
        assert_eq!(
            NEG_RISK_EXCHANGE_V2,
            "0xe2222d279d744050d28e00520010520000310F59"
        );
        assert_eq!(
            NEG_RISK_ADAPTER,
            "0xd91E80cF2E7be2e162c6513ceD06f1dD0dA35296"
        );
        assert_eq!(
            COLLATERAL_PUSD,
            "0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB"
        );
        assert_eq!(
            CONDITIONAL_TOKENS,
            "0x4D97DCd97eC945f40cF65F87097ACe5EA0476045"
        );
        assert_eq!(
            COLLATERAL_ONRAMP,
            "0x93070a847efEf7F70739046A929D47a521F5B8ee"
        );
    }

    #[test]
    fn unsupported_tick_size_is_rejected_before_signing() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let rules = rules(Decimal::new(3, 3));
        let price = Decimal::new(5, 1);
        let limit = OrderArgs::new("123456", price, Decimal::from(5), Side::BUY);
        let market = market_args(Decimal::from(5), price);

        for result in [
            builder.create_order(&limit, &rules, NOW_MS),
            builder.create_market_order(&market, price, &rules, NOW_MS),
        ] {
            assert!(matches!(result, Err(PolyfillError::Validation { .. })));
        }
    }

    #[test]
    fn wallet_identity_and_approvals_follow_the_order_route() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let owner = signer.address();
        let smart = Address::from([17; 20]);
        for (wallet, code, maker, order_signer) in [
            (Wallet::Eoa, 0, owner, owner),
            (Wallet::Proxy(smart), 1, smart, owner),
            (Wallet::Safe(smart), 2, smart, owner),
            (Wallet::Deposit(smart), 3, smart, smart),
        ] {
            let builder = OrderBuilder::new(signer.clone(), wallet).unwrap();
            for (route, exchange, ledger, adapter) in [
                (
                    Route::Ctf { neg_risk: false },
                    EXCHANGE_V2,
                    CONDITIONAL_TOKENS,
                    None,
                ),
                (
                    Route::Ctf { neg_risk: true },
                    NEG_RISK_EXCHANGE_V2,
                    CONDITIONAL_TOKENS,
                    Some(NEG_RISK_ADAPTER),
                ),
                (
                    Route::V2,
                    "0xe3333700cA9d93003F00f0F71f8515005F6c00Aa",
                    "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF",
                    None,
                ),
            ] {
                let rules = OrderRules {
                    route,
                    ..rules(dec!(0.01))
                };
                for (side, ledger) in [(Side::BUY, COLLATERAL_PUSD), (Side::SELL, ledger)] {
                    assert_eq!(
                        builder.trading_approval(side, route),
                        TradingApproval {
                            owner: maker,
                            ledger,
                            exchange,
                            adapter
                        }
                    );
                }
                let signed = builder
                    .build_signed_order(
                        "123",
                        Side::BUY,
                        &rules,
                        OrderAmounts {
                            maker: 100,
                            taker: 200,
                            market_buy: false,
                        },
                        7,
                        NOW_MS,
                    )
                    .unwrap();
                assert_eq!(signed.maker, maker.to_checksum(None));
                assert_eq!(signed.signer, order_signer.to_checksum(None));
                assert_eq!(signed.signature_type, code);
                let signature = alloy_primitives::hex::decode(&signed.signature).unwrap();
                let id = signed.id.parse::<B256>().unwrap();
                if code == 3 {
                    assert_deposit_envelope(&signature, id, route, &signer, smart);
                } else {
                    use alloy_signer::SignerSync;
                    assert_eq!(
                        signature.as_slice(),
                        signer.sign_hash_sync(&id).unwrap().as_bytes()
                    );
                }
            }
        }
    }

    fn assert_deposit_envelope(
        signature: &[u8],
        id: B256,
        route: Route,
        signer: &PrivateKeySigner,
        maker: Address,
    ) {
        use alloy_primitives::keccak256;
        use alloy_signer::SignerSync;
        use alloy_sol_types::SolStruct;

        let schema = crate::auth::Order::eip712_encode_type();
        let domain = order_eip712_domain(route).separator();
        assert_eq!(&signature[65..97], domain.as_slice());
        let contents = &signature[97..129];
        assert_eq!(
            id,
            keccak256([b"\x19\x01".as_slice(), domain.as_slice(), contents].concat())
        );
        assert_eq!(&signature[129..signature.len() - 2], schema.as_bytes());
        assert_eq!(
            &signature[signature.len() - 2..],
            &(schema.len() as u16).to_be_bytes()
        );

        // Independently ABI-encode the documented TypedDataSign fields as 32-byte words.
        let nested = keccak256(
            [
                keccak256(format!(
                    "TypedDataSign(Order contents,string name,string version,uint256 chainId,\
                 address verifyingContract,bytes32 salt){schema}"
                )),
                B256::from_slice(contents),
                keccak256("DepositWallet"),
                keccak256("1"),
                B256::from(U256::from(137).to_be_bytes::<32>()),
                maker.into_word(),
                B256::ZERO,
            ]
            .iter()
            .flat_map(|word| word.as_slice())
            .copied()
            .collect::<Vec<_>>(),
        );
        let digest =
            keccak256([b"\x19\x01".as_slice(), domain.as_slice(), nested.as_slice()].concat());
        assert_eq!(
            &signature[..65],
            signer.sign_hash_sync(&digest).unwrap().as_bytes()
        );
    }

    #[test]
    fn rejects_invalid_wallet_pairs_before_signing() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let owner = signer.address();
        let smart = Address::from([17; 20]);
        assert!(Wallet::from_parts(4, smart, owner).is_err());
        assert!(Wallet::from_parts(0, smart, owner).is_err());
        for code in 1..=3 {
            assert!(Wallet::from_parts(code, owner, owner).is_err());
            assert!(Wallet::from_parts(code, Address::ZERO, owner).is_err());
        }
        assert!(OrderBuilder::new(signer, Wallet::Deposit(owner)).is_err());
    }

    #[test]
    fn signing_domains_match_independent_vectors_before_post() {
        // eth-account 0.13.7: Account.sign_message(encode_typed_data(domain, types, message)).
        // Reuse the same synthetic decimal ID so only the signing domain changes.
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let id = "987654321012345678909876543210123456789098765432101234567890";
        let vectors = [
            (
                "v1",
                Some(false),
                "0xc8418207db1ca68ca71e0f67ecd440fab5e791df922cdaa8a810965805d12b2e",
                concat!(
                    "0xf9a7a95054bfaca8cc56e22a07d7969d9d55cfff802ccd344f9961018b578464",
                    "109b53094a34f8c17459078ecae12061d5d6c1dcbf92316b68f59864fd5b56871c"
                ),
            ),
            (
                "v1",
                Some(true),
                "0x0571a1f4995938a8790f31aeb510c8a23c6f9b77be084413171137585821dba0",
                concat!(
                    "0xcd6b12a67ba7f69290f73d339b0a1bca228175f03c93b2ab05131109c25f01ba",
                    "71c1dea8d8a7dd7c62e86ab9ac9dea00c3c6a85883ec4fdb1efb3b0deb8f3c4f1c"
                ),
            ),
            (
                "v2",
                None,
                "0x61f966134d5784d85cc38d6d50773a5756fea73d43dd4f5260ec04f4ddaf1e18",
                concat!(
                    "0x4b2b4998943e09b06d95857adb1302dfde2d22e37c3897a3351589a9927c0fa0",
                    "67fdbfbc9e5374582ad08686de7eccc12008e04551b7fdaf642542014ce11c851c"
                ),
            ),
        ];
        for (version, neg_risk, expected_id, signature) in vectors {
            let rules = OrderRules {
                route: Route::from_version(version, neg_risk).unwrap(),
                builder: B256::from([7; 32]),
                ..rules(dec!(0.01))
            };
            let signed = builder
                .build_signed_order(
                    id,
                    Side::BUY,
                    &rules,
                    OrderAmounts {
                        maker: 1_000_000,
                        taker: 2_000_000,
                        market_buy: false,
                    },
                    12_345_678_901,
                    1_777_000_000_123,
                )
                .unwrap();
            assert_eq!(signed.id, expected_id);
            assert_eq!(signed.signature, signature);
            assert_eq!(signed.token_id, id);
            assert_eq!(signed.timestamp, "1777000000123");
            assert_eq!(signed.builder, rules.builder.to_string());
            assert_eq!(signed.metadata, B256::ZERO.to_string());
        }
    }

    #[test]
    fn unsupported_or_incomplete_versions_have_no_signing_route() {
        for version in ["", "v3", "2", "3", "V2", "v1 "] {
            assert!(matches!(
                Route::from_version(version, Some(false)),
                Err(PolyfillError::UnsupportedProtocolVersion(value)) if value == version
            ));
        }
        assert!(matches!(
            Route::from_version("v1", None),
            Err(PolyfillError::Validation { .. })
        ));
    }

    #[test]
    fn test_seed_generation_uniqueness() {
        let mut seeds = std::collections::HashSet::new();

        // Generate 1000 seeds and ensure they're all unique
        for _ in 0..1000 {
            let seed = generate_seed(NOW_MS);
            assert!(seeds.insert(seed), "Duplicate seed generated");
        }
    }

    #[test]
    fn test_seed_generation_range() {
        for _ in 0..100 {
            let seed = generate_seed(NOW_MS);
            // Seeds should be positive and within reasonable range
            assert!(seed > 0);
            assert!(seed < u64::MAX);
        }
    }
}
