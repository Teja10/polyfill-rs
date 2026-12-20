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
use rust_decimal::RoundingStrategy::{AwayFromZero, MidpointTowardZero, ToZero};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::LazyLock;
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

/// Rounding configuration for different tick sizes
pub struct RoundConfig {
    price: u32,
    size: u32,
    amount: u32,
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

/// Rounding configurations for different tick sizes
static ROUNDING_CONFIG: LazyLock<HashMap<Decimal, RoundConfig>> = LazyLock::new(|| {
    HashMap::from([
        (
            Decimal::from_str("0.1").unwrap(),
            RoundConfig {
                price: 1,
                size: 2,
                amount: 3,
            },
        ),
        (
            Decimal::from_str("0.01").unwrap(),
            RoundConfig {
                price: 2,
                size: 2,
                amount: 4,
            },
        ),
        (
            Decimal::from_str("0.001").unwrap(),
            RoundConfig {
                price: 3,
                size: 2,
                amount: 5,
            },
        ),
        (
            Decimal::from_str("0.0001").unwrap(),
            RoundConfig {
                price: 4,
                size: 2,
                amount: 6,
            },
        ),
    ])
});

fn rounding_config(options: &OrderOptions) -> Result<&'static RoundConfig> {
    let tick_size = options
        .tick_size
        .ok_or_else(|| PolyfillError::validation("Cannot create order without tick size"))?;
    ROUNDING_CONFIG
        .get(&tick_size)
        .ok_or_else(|| PolyfillError::validation(format!("Unsupported tick size: {tick_size}")))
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

/// Convert decimal to token units (multiply by 1e6)
fn decimal_to_token_u32(amt: Decimal) -> u32 {
    let mut amt = Decimal::from_scientific("1e6").expect("1e6 is not scientific") * amt;
    if amt.scale() > 0 {
        amt = amt.round_dp_with_strategy(0, MidpointTowardZero);
    }
    amt.try_into().expect("Couldn't round decimal to integer")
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

    /// Fix amount rounding according to configuration
    fn fix_amount_rounding(&self, mut amt: Decimal, round_config: &RoundConfig) -> Decimal {
        if amt.scale() > round_config.amount {
            amt = amt.round_dp_with_strategy(round_config.amount + 4, AwayFromZero);
            if amt.scale() > round_config.amount {
                amt = amt.round_dp_with_strategy(round_config.amount, ToZero);
            }
        }
        amt
    }

    /// Get order amounts (maker and taker) for a regular order
    fn get_order_amounts(
        &self,
        side: Side,
        size: Decimal,
        price: Decimal,
        round_config: &RoundConfig,
    ) -> (u32, u32) {
        let raw_price = price.round_dp_with_strategy(round_config.price, MidpointTowardZero);

        match side {
            Side::BUY => {
                let raw_taker_amt = size.round_dp_with_strategy(round_config.size, ToZero);
                let raw_maker_amt = raw_taker_amt * raw_price;
                let raw_maker_amt = self.fix_amount_rounding(raw_maker_amt, round_config);
                (
                    decimal_to_token_u32(raw_maker_amt),
                    decimal_to_token_u32(raw_taker_amt),
                )
            },
            Side::SELL => {
                let raw_maker_amt = size.round_dp_with_strategy(round_config.size, ToZero);
                let raw_taker_amt = raw_maker_amt * raw_price;
                let raw_taker_amt = self.fix_amount_rounding(raw_taker_amt, round_config);

                (
                    decimal_to_token_u32(raw_maker_amt),
                    decimal_to_token_u32(raw_taker_amt),
                )
            },
        }
    }

    /// Get order amounts for a market order
    fn get_market_order_amounts(
        &self,
        amount: Decimal,
        price: Decimal,
        round_config: &RoundConfig,
    ) -> (u32, u32) {
        let raw_maker_amt = amount.round_dp_with_strategy(round_config.size, ToZero);
        let raw_price = price.round_dp_with_strategy(round_config.price, MidpointTowardZero);

        let raw_taker_amt = raw_maker_amt / raw_price;
        let raw_taker_amt = self.fix_amount_rounding(raw_taker_amt, round_config);

        (
            decimal_to_token_u32(raw_maker_amt),
            decimal_to_token_u32(raw_taker_amt),
        )
    }

    /// Calculate market price from order book levels
    pub fn calculate_market_price(
        &self,
        positions: &[crate::types::BookLevel],
        amount_to_match: Decimal,
    ) -> Result<Decimal> {
        let mut sum = Decimal::ZERO;

        for level in positions {
            sum += level.size * level.price;
            if sum >= amount_to_match {
                return Ok(level.price);
            }
        }

        Err(PolyfillError::order(
            format!(
                "Not enough liquidity to create market order with amount {}",
                amount_to_match
            ),
            crate::errors::OrderErrorKind::InsufficientBalance,
        ))
    }

    /// Create a market order
    pub fn create_market_order(
        &self,
        chain_id: u64,
        order_args: &MarketOrderArgs,
        price: Decimal,
        options: &OrderOptions,
    ) -> Result<SignedOrderWithHash> {
        let (maker_amount, taker_amount) =
            self.get_market_order_amounts(order_args.amount, price, rounding_config(options)?);

        self.build_signed_order(
            &order_args.token_id,
            Side::BUY,
            chain_id,
            options,
            maker_amount,
            taker_amount,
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
        let (maker_amount, taker_amount) = self.get_order_amounts(
            order_args.side,
            order_args.size,
            order_args.price,
            rounding_config(options)?,
        );

        self.build_signed_order(
            &order_args.token_id,
            order_args.side,
            chain_id,
            options,
            maker_amount,
            taker_amount,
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
        maker_amount: u32,
        taker_amount: u32,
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
            makerAmount: U256::from(maker_amount),
            takerAmount: U256::from(taker_amount),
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
                maker_amount: maker_amount.to_string(),
                taker_amount: taker_amount.to_string(),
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

    #[test]
    fn test_decimal_to_token_u32() {
        let result = decimal_to_token_u32(Decimal::from_str("1.5").unwrap());
        assert_eq!(result, 1_500_000);
    }

    #[test]
    fn test_generate_seed() {
        let seed1 = generate_seed();
        let seed2 = generate_seed();
        assert_ne!(seed1, seed2);
    }

    #[test]
    fn test_decimal_to_token_u32_edge_cases() {
        // Test zero
        let result = decimal_to_token_u32(Decimal::ZERO);
        assert_eq!(result, 0);

        // Test small decimal
        let result = decimal_to_token_u32(Decimal::from_str("0.000001").unwrap());
        assert_eq!(result, 1);

        // Test large number
        let result = decimal_to_token_u32(Decimal::from_str("1000.0").unwrap());
        assert_eq!(result, 1_000_000_000);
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
        options.tick_size = Some(Decimal::new(5, 3));
        let price = Decimal::new(5, 1);
        let limit = OrderArgs::new("123456", price, Decimal::from(5), Side::BUY);
        let market = MarketOrderArgs {
            token_id: "123456".to_owned(),
            amount: Decimal::from(5),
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
            neg_risk: Some(false),
            builder: B256::ZERO,
        };
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();

        let order = builder
            .create_order(137, &order_args, 123, &options)
            .unwrap();

        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let timestamp = order.order.timestamp.parse::<u128>().unwrap();
        assert!(timestamp >= before);
        assert!(timestamp <= after);
        assert!(timestamp >= 1_000_000_000_000);
        assert_eq!(order.order.expiration, "123");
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
                        100,
                        200,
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
                protocol: version.parse().unwrap(),
                tick_size: None,
                neg_risk,
                builder: B256::from([7; 32]),
            };
            let signed = builder
                .build_signed_order(
                    id,
                    Side::BUY,
                    137,
                    &options,
                    1_000_000,
                    2_000_000,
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
