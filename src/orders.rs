//! Order creation and signing functionality
//!
//! This module handles the complex process of creating and signing orders
//! for the Polymarket CLOB, including EIP-712 signature generation.

use crate::auth::sign_order_message;
use crate::client::OrderArgs;
use crate::errors::{PolyfillError, Result};
use crate::types::{
    MarketOrderArgs, OrderOptions, OrderProtocol, Side, SignedOrderRequest, SignedOrderWithHash,
};
use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use rand::Rng;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Contract configuration
pub struct ContractConfig {
    pub exchange: String,
    pub collateral: String,
    pub conditional_tokens: String,
}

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
fn price_grid(price: Decimal, options: &OrderOptions) -> Result<(u64, u64)> {
    let tick = options
        .tick_size
        .ok_or_else(|| PolyfillError::validation("Missing tick size"))?;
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

fn input_units(value: Decimal, minimum: Option<Decimal>, unit: &str) -> Result<u64> {
    let minimum = minimum
        .filter(|min| *min > Decimal::ZERO)
        .ok_or_else(|| PolyfillError::validation(format!("Missing positive minimum in {unit}")))?;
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
    fn limit(args: &OrderArgs, options: &OrderOptions) -> Result<Self> {
        let (price, _) = price_grid(args.price, options)?;
        let shares = input_units(args.size, options.minimum_order_size, "shares")?;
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

    fn market_buy(amount: Decimal, price: Decimal, options: &OrderOptions) -> Result<Self> {
        let (price, quantum) = price_grid(price, options)?;
        let cash = input_units(amount, options.minimum_market_buy_cash, "USD")?;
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

fn ctf_exchange(neg_risk: bool) -> &'static str {
    if neg_risk {
        NEG_RISK_EXCHANGE_V2
    } else {
        EXCHANGE_V2
    }
}

/// Resolve the exchange and domain version together for Polygon orders.
/// CTF requires a risk selection; all Protocol V2 positions use ExchangeV3.
pub(crate) fn order_eip712_domain(
    chain_id: u64,
    options: &OrderOptions,
) -> Result<alloy_sol_types::Eip712Domain> {
    if chain_id != 137 {
        return Err(PolyfillError::config(format!(
            "Unsupported order chain: {chain_id}"
        )));
    }
    let (exchange, version) = exchange_route(options)?;
    let address = Address::from_str(exchange)
        .map_err(|e| PolyfillError::config(format!("Invalid exchange address: {e}")))?;
    Ok(alloy_sol_types::eip712_domain!(
        name: "Polymarket CTF Exchange",
        version: version,
        chain_id: chain_id,
        verifying_contract: address,
    ))
}

fn exchange_route(options: &OrderOptions) -> Result<(&'static str, &'static str)> {
    Ok(match (options.protocol, options.neg_risk) {
        (OrderProtocol::Ctf, Some(neg_risk)) => (ctf_exchange(neg_risk), "2"),
        (OrderProtocol::Ctf, None) => {
            return Err(PolyfillError::validation(
                "Cannot create CTF order without neg_risk",
            ));
        },
        (OrderProtocol::V2, _) => ("0xe3333700cA9d93003F00f0F71f8515005F6c00Aa", "3"),
    })
}

/// Return the CTF contracts for `chain_id` and `neg_risk`, or None outside Polygon.
pub fn get_contract_config(chain_id: u64, neg_risk: bool) -> Option<ContractConfig> {
    if chain_id != 137 {
        return None;
    }
    Some(ContractConfig {
        exchange: ctf_exchange(neg_risk).to_owned(),
        collateral: COLLATERAL_PUSD.to_string(),
        conditional_tokens: CONDITIONAL_TOKENS.to_string(),
    })
}

fn current_timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards")
        .as_millis()
}

/// Generate a random seed for order salt
fn generate_seed() -> u64 {
    let mut rng = rand::thread_rng();
    let y: f64 = rng.gen();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards")
        .as_secs();
    (timestamp as f64 * y) as u64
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

    /// Resolve approvals for the selected side and market, failing on missing CTF risk.
    pub fn trading_approval(&self, side: Side, options: &OrderOptions) -> Result<TradingApproval> {
        let (exchange, _) = exchange_route(options)?;
        let ledger = match (side, options.protocol) {
            (Side::BUY, _) => COLLATERAL_PUSD,
            (Side::SELL, OrderProtocol::Ctf) => CONDITIONAL_TOKENS,
            (Side::SELL, OrderProtocol::V2) => "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF",
        };
        Ok(TradingApproval {
            owner: self.wallet.maker(self.signer.address()),
            ledger,
            exchange,
            adapter: (exchange == NEG_RISK_EXCHANGE_V2).then_some(NEG_RISK_ADAPTER),
        })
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

    /// Sign a market BUY at `price` using the chain and market settings provided.
    /// Reject invalid amounts, prices and ceilings, including rounding above the ceiling.
    pub fn create_market_order(
        &self,
        chain_id: u64,
        order_args: &MarketOrderArgs,
        price: Decimal,
        options: &OrderOptions,
    ) -> Result<SignedOrderWithHash> {
        let amounts = OrderAmounts::market_buy(order_args.amount, price, options)?;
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
            chain_id,
            options,
            amounts,
            0,
            generate_seed(),
            current_timestamp_ms(),
        )
    }

    /// Create a regular order
    pub fn create_order(
        &self,
        chain_id: u64,
        order_args: &OrderArgs,
        expiration: u64,
        options: &OrderOptions,
    ) -> Result<SignedOrderWithHash> {
        let amounts = OrderAmounts::limit(order_args, options)?;
        if expiration != 0 {
            crate::types::validate_gtd(expiration, crate::types::unix_seconds()?)?;
        }

        self.build_signed_order(
            &order_args.token_id,
            order_args.side,
            chain_id,
            options,
            amounts,
            expiration,
            generate_seed(),
            current_timestamp_ms(),
        )
    }

    /// Build and sign an order
    #[allow(clippy::too_many_arguments)]
    fn build_signed_order(
        &self,
        token_id: &str,
        side: Side,
        chain_id: u64,
        options: &OrderOptions,
        amounts: OrderAmounts,
        expiration: u64,
        seed: u64,
        timestamp: u128,
    ) -> Result<SignedOrderWithHash> {
        let u256_token_id = U256::from_str_radix(token_id, 10)
            .map_err(|e| PolyfillError::validation(format!("Incorrect tokenId format: {}", e)))?;

        let order = crate::auth::Order {
            salt: U256::from(seed),
            maker: self.wallet.maker(self.signer.address()),
            signer: self.wallet.order_signer(self.signer.address()),
            tokenId: u256_token_id,
            makerAmount: U256::from(amounts.maker),
            takerAmount: U256::from(amounts.taker),
            side: side as u8,
            signatureType: self.wallet.signature_type(),
            timestamp: U256::from(timestamp),
            metadata: B256::ZERO,
            builder: options.builder,
        };

        let (expected_order_id, signature) =
            sign_order_message(&self.signer, &order, chain_id, options)?;

        Ok(SignedOrderWithHash {
            expected_order_id,
            order: SignedOrderRequest {
                salt: seed,
                maker: order.maker.to_checksum(None),
                signer: order.signer.to_checksum(None),
                token_id: token_id.to_owned(),
                maker_amount: amounts.maker.to_string(),
                taker_amount: amounts.taker.to_string(),
                market_buy: amounts.market_buy,
                expiration: expiration.to_string(),
                side: side.as_str().to_string(),
                signature_type: order.signatureType,
                timestamp: timestamp.to_string(),
                metadata: order.metadata.to_string(),
                builder: order.builder.to_string(),
                signature,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn options(tick: Decimal) -> OrderOptions {
        OrderOptions {
            tick_size: Some(tick),
            minimum_order_size: Some(dec!(5)),
            minimum_market_buy_cash: Some(dec!(1)),
            ..OrderOptions::new(OrderProtocol::V2)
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
                assert!(OrderAmounts::limit(&args, &options(tick)).is_ok());
            }
        }
        let grid = options(dec!(0.0025));
        for side in [Side::BUY, Side::SELL] {
            let mut args = OrderArgs::new("123", dec!(0.5025), dec!(10.12), side);
            let signed = builder.create_order(137, &args, 0, &grid).unwrap().order;
            let (cash, shares) = match side {
                Side::BUY => (signed.maker_amount, signed.taker_amount),
                Side::SELL => (signed.taker_amount, signed.maker_amount),
            };
            assert_eq!(cash, "5085300");
            assert_eq!(shares, "10120000");
            assert!(builder
                .create_order(137, &args, 0, &options(dec!(0.005)))
                .is_err());
            for size in [
                dec!(10.123),
                dec!(4.99),
                Decimal::ZERO,
                Decimal::MAX,
                Decimal::MIN,
            ] {
                args.size = size;
                assert!(builder.create_order(137, &args, 0, &grid).is_err());
            }
        }
        let mut args = OrderArgs::new("123", dec!(0.5), dec!(10000), Side::BUY);
        let signed = builder.create_order(137, &args, 0, &grid).unwrap().order;
        assert_eq!(signed.maker_amount, "5000000000");
        assert_eq!(signed.taker_amount, "10000000000");
        for price in [Decimal::ZERO, Decimal::ONE, Decimal::MAX, dec!(0.50251)] {
            args.price = price;
            assert!(OrderAmounts::limit(&args, &grid).is_err());
        }
    }

    #[test]
    fn limit_cash_preserves_six_decimal_units() {
        let mut grid = options(dec!(0.0001));
        grid.minimum_order_size = Some(dec!(0.01));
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
            assert!(!error.is_critical());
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
        let grid = options(dec!(0.01));
        let mut args = MarketOrderArgs {
            token_id: "123".into(),
            amount: dec!(1.01),
            max_price: dec!(0.52001),
        };
        let signed = builder
            .create_market_order(137, &args, dec!(0.52), &grid)
            .unwrap()
            .order;
        assert_eq!(signed.maker_amount, "1010000");
        assert_eq!(signed.taker_amount, "1942300");
        for amount in [dec!(1.011), dec!(0.99), Decimal::MAX, Decimal::MIN] {
            args.amount = amount;
            assert!(builder
                .create_market_order(137, &args, dec!(0.52), &grid)
                .is_err());
        }
        for (tick, price, expected) in [
            (dec!(0.01), dec!(0.52), 19_230_700),
            (dec!(0.005), dec!(0.505), 19_801_980),
            (dec!(0.0025), dec!(0.5025), 19_900_497),
        ] {
            assert_eq!(
                OrderAmounts::market_buy(dec!(10), price, &options(tick))
                    .unwrap()
                    .taker,
                expected
            );
        }
        assert!(OrderAmounts::market_buy(dec!(1.01), dec!(0.9), &options(dec!(0.1))).is_err());
        assert!(
            OrderAmounts::market_buy(dec!(10000000000), dec!(0.0001), &options(dec!(0.0001)))
                .is_err()
        );
    }

    #[test]
    fn market_buy_bounds_signed_price_at_full_decimal_precision() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let grid = options(dec!(0.01));
        let buy = |price, max_price| {
            let args = MarketOrderArgs {
                token_id: "123".into(),
                amount: dec!(1.01),
                max_price,
            };
            builder.create_market_order(137, &args, price, &grid)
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
    fn applicable_minimum_is_required() {
        let mut grid = options(dec!(0.01));
        grid.minimum_order_size = None;
        let args = OrderArgs::new("123", dec!(0.5), dec!(10), Side::BUY);
        assert!(OrderAmounts::limit(&args, &grid).is_err());
        assert!(OrderAmounts::market_buy(dec!(1), args.price, &grid).is_ok());
        grid.minimum_order_size = Some(dec!(10));
        grid.minimum_market_buy_cash = None;
        assert!(OrderAmounts::limit(&args, &grid).is_ok());
        assert!(OrderAmounts::market_buy(dec!(100), args.price, &grid).is_err());
    }

    #[test]
    fn test_generate_seed() {
        let seed1 = generate_seed();
        let seed2 = generate_seed();
        assert_ne!(seed1, seed2);
    }

    #[test]
    fn test_get_contract_config() {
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

        let config = get_contract_config(137, false).unwrap();
        assert_eq!(config.exchange, EXCHANGE_V2);
        assert_eq!(config.collateral, COLLATERAL_PUSD);
        assert_eq!(config.conditional_tokens, CONDITIONAL_TOKENS);

        let config_neg = get_contract_config(137, true).unwrap();
        assert_eq!(config_neg.exchange, NEG_RISK_EXCHANGE_V2);
        assert_eq!(config_neg.collateral, COLLATERAL_PUSD);
        assert_eq!(config_neg.conditional_tokens, CONDITIONAL_TOKENS);

        let config_unsupported = get_contract_config(999, false);
        assert!(config_unsupported.is_none());
    }

    #[test]
    fn unsupported_tick_size_is_rejected_before_signing() {
        let signer = PrivateKeySigner::from_bytes(&B256::from([42; 32])).unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let mut options = OrderOptions::new(OrderProtocol::V2);
        options.tick_size = Some(Decimal::new(3, 3));
        options.minimum_order_size = Some(Decimal::ONE);
        options.minimum_market_buy_cash = Some(Decimal::ONE);
        let price = Decimal::new(5, 1);
        let limit = OrderArgs::new("123456", price, Decimal::from(5), Side::BUY);
        let market = MarketOrderArgs {
            token_id: "123456".to_owned(),
            amount: Decimal::from(5),
            max_price: price,
        };

        for result in [
            builder.create_order(137, &limit, 0, &options),
            builder.create_market_order(137, &market, price, &options),
        ] {
            assert!(matches!(result, Err(PolyfillError::Validation { .. })));
        }
    }

    #[test]
    fn test_signed_order_timestamp_is_millis_and_expiration_is_wire_only() {
        let signer: PrivateKeySigner =
            "0x1234567890123456789012345678901234567890123456789012345678901234"
                .parse()
                .unwrap();
        let builder = OrderBuilder::new(signer, Wallet::Eoa).unwrap();
        let order_args = OrderArgs::new(
            "123456",
            Decimal::from_str("0.50").unwrap(),
            Decimal::from_str("5").unwrap(),
            Side::BUY,
        );
        let options = OrderOptions {
            protocol: OrderProtocol::Ctf,
            tick_size: Some(Decimal::from_str("0.01").unwrap()),
            minimum_order_size: Some(Decimal::from(5)),
            minimum_market_buy_cash: None,
            neg_risk: Some(false),
            builder: B256::ZERO,
        };
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();

        let expiration = crate::types::unix_seconds().unwrap() + 3600;
        let order = builder
            .create_order(137, &order_args, expiration, &options)
            .unwrap();

        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let timestamp = order.order.timestamp.parse::<u128>().unwrap();
        assert!(timestamp >= before);
        assert!(timestamp <= after);
        assert!(timestamp >= 1_000_000_000_000);
        assert_eq!(order.order.expiration, expiration.to_string());
        assert_eq!(
            order.order.builder,
            "0x0000000000000000000000000000000000000000000000000000000000000000"
        );
        assert_eq!(
            order.order.metadata,
            "0x0000000000000000000000000000000000000000000000000000000000000000"
        );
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
            for (protocol, risk, exchange, ledger, adapter) in [
                (
                    OrderProtocol::Ctf,
                    false,
                    EXCHANGE_V2,
                    CONDITIONAL_TOKENS,
                    None,
                ),
                (
                    OrderProtocol::Ctf,
                    true,
                    NEG_RISK_EXCHANGE_V2,
                    CONDITIONAL_TOKENS,
                    Some(NEG_RISK_ADAPTER),
                ),
                (
                    OrderProtocol::V2,
                    true,
                    "0xe3333700cA9d93003F00f0F71f8515005F6c00Aa",
                    "0x006F54F7f9A22e0000CC2AB60031000000ae9fEF",
                    None,
                ),
            ] {
                let mut options = OrderOptions::new(protocol);
                options.neg_risk = Some(risk);
                for (side, ledger) in [(Side::BUY, COLLATERAL_PUSD), (Side::SELL, ledger)] {
                    assert_eq!(
                        builder.trading_approval(side, &options).unwrap(),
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
                        137,
                        &options,
                        OrderAmounts {
                            maker: 100,
                            taker: 200,
                            market_buy: false,
                        },
                        0,
                        7,
                        1_777_000_000_123,
                    )
                    .unwrap();
                assert_eq!(signed.order.maker, maker.to_checksum(None));
                assert_eq!(signed.order.signer, order_signer.to_checksum(None));
                assert_eq!(signed.order.signature_type, code);
                let signature = alloy_primitives::hex::decode(&signed.order.signature).unwrap();
                let id = signed.expected_order_id.parse::<B256>().unwrap();
                if code == 3 {
                    assert_deposit_envelope(&signature, id, &options, &signer, smart);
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
        options: &OrderOptions,
        signer: &PrivateKeySigner,
        maker: Address,
    ) {
        use alloy_primitives::keccak256;
        use alloy_signer::SignerSync;
        use alloy_sol_types::SolStruct;

        let schema = crate::auth::Order::eip712_encode_type();
        let domain = order_eip712_domain(137, options).unwrap().separator();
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
            let options = OrderOptions {
                neg_risk,
                builder: B256::from([7; 32]),
                ..OrderOptions::new(version.parse().unwrap())
            };
            let signed = builder
                .build_signed_order(
                    id,
                    Side::BUY,
                    137,
                    &options,
                    OrderAmounts {
                        maker: 1_000_000,
                        taker: 2_000_000,
                        market_buy: false,
                    },
                    0,
                    12_345_678_901,
                    1_777_000_000_123,
                )
                .unwrap();
            assert_eq!(signed.expected_order_id, expected_id);
            assert_eq!(signed.order.signature, signature);
            assert_eq!(signed.order.token_id, id);
            assert_eq!(signed.order.builder, options.builder.to_string());
            assert_eq!(signed.order.metadata, B256::ZERO.to_string());
        }
    }

    #[test]
    fn unsupported_versions_cannot_construct_signing_options() {
        for version in ["", "v3", "2", "3", "V2", "v1 "] {
            assert!(matches!(
                version.parse::<OrderProtocol>().map(OrderOptions::new),
                Err(PolyfillError::UnsupportedProtocolVersion(value)) if value == version
            ));
        }
    }

    #[test]
    fn signing_domain_rejects_missing_ctf_risk_and_unsupported_chains() {
        let ctf = OrderOptions::new(OrderProtocol::Ctf);
        assert!(matches!(
            order_eip712_domain(137, &ctf),
            Err(PolyfillError::Validation { .. })
        ));
        let mut v2 = OrderOptions::new(OrderProtocol::V2);
        assert!(matches!(
            order_eip712_domain(1, &v2),
            Err(PolyfillError::Config { .. })
        ));
        let domain = order_eip712_domain(137, &v2).unwrap();
        v2.neg_risk = Some(true);
        assert_eq!(order_eip712_domain(137, &v2).unwrap(), domain);
    }

    #[test]
    fn test_seed_generation_uniqueness() {
        let mut seeds = std::collections::HashSet::new();

        // Generate 1000 seeds and ensure they're all unique
        for _ in 0..1000 {
            let seed = generate_seed();
            assert!(seeds.insert(seed), "Duplicate seed generated");
        }
    }

    #[test]
    fn test_seed_generation_range() {
        for _ in 0..100 {
            let seed = generate_seed();
            // Seeds should be positive and within reasonable range
            assert!(seed > 0);
            assert!(seed < u64::MAX);
        }
    }
}
